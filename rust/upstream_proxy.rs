//! CCR upstreamproxy — `src/upstreamproxy/upstreamproxy.ts` (285 lines) plus the
//! CONNECT-over-WebSocket relay `src/upstreamproxy/relay.ts` (455 lines).
//!
//! What legacy does, and therefore what this ports:
//!
//! 1. [`proxy_gate`] decides whether the proxy may run at all. Two env markers,
//!    both `isEnvTruthy` (`upstreamproxy.ts:85-94`): `CLAUDE_CODE_REMOTE` (the
//!    CCR/remote-session marker, read at `src/entrypoints/init.ts:169`) and
//!    `CCR_UPSTREAM_PROXY_ENABLED`. The second one is evaluated server-side,
//!    where GrowthBook is warm, and injected through
//!    `StartupContext.EnvironmentVariables` — the comment at
//!    `upstreamproxy.ts:88-91` records why a client-side GB check is useless
//!    here (every CCR session is a fresh container with no cache, so the client
//!    always read the default `false`). Then `CLAUDE_CODE_REMOTE_SESSION_ID`
//!    must be set (`:96-103`) and `/run/ccr/session_token` must hold a token
//!    (`:105-110`).
//! 2. [`init_upstream_proxy`] downloads the upstreamproxy CA cert, concatenates
//!    it with the system bundle, starts [`UpstreamProxyRelay`], and only then
//!    unlinks the token file (`:132-150`) so a supervisor restart can retry
//!    while anything upstream of the listener is still failing.
//! 3. [`get_upstream_proxy_env`] is the map every agent subprocess inherits
//!    (`:160-199`), registered with `subprocessEnv()` in legacy
//!    (`src/utils/subprocessEnv.ts:52-61`) so Bash/MCP/LSP/hooks all route
//!    through the local relay.
//!
//! The relay is a localhost TCP listener that accepts HTTP `CONNECT` from
//! curl/gh/kubectl, and tunnels the bytes over a WebSocket to the CCR
//! upstreamproxy endpoint, which MITMs TLS, injects org credentials, and
//! forwards to the real upstream (`relay.ts:1-17`).
//!
//! WHY a WebSocket and not raw CONNECT — quoted from `relay.ts:10-16`: "CCR
//! ingress is GKE L7 with path-prefix routing; there's no connect_matcher in
//! cdk-constructs. The session-ingress tunnel
//! (sessions/tunnel/v1alpha/tunnel.proto) already uses this pattern." Bytes are
//! wrapped in `UpstreamProxyChunk` (`message UpstreamProxyChunk { bytes data =
//! 1; }`) for compatibility with `gateway.NewWebSocketStreamAdapter`; the
//! hand-rolled codec lives in [`encode_chunk`] / [`decode_chunk`] and needs no
//! protobuf dependency.
//!
//! # Seams
//!
//! Pure, socket-free and unit-tested directly: [`parse_connect_line`] (the
//! `CONNECT` request-line predicate), [`parse_connect`] (the accumulate/limits
//! state machine), [`encode_chunk`] / [`decode_chunk`], [`upstream_proxy_env`]
//! (the env map), [`proxy_gate`], and the URL/CA-bundle builders
//! ([`ws_url`], [`ca_cert_url`], [`ca_bundle_contents`]).
//!
//! Sockets live only in [`UpstreamProxyRelay`] and [`dial_websocket`]; the
//! integration tests drive a real `127.0.0.1:0` listener with a fake
//! `tungstenite` WS server, the same fixture shape as `rust/voice/tests.rs`.
//!
//! # Deliberate divergences, measured
//!
//! * **Threads, not an event loop.** Legacy's relay is callback-driven over
//!   Node/Bun sockets (`relay.ts:155-289`). This port has
//!   no async runtime in the call path, and the async WS client that would
//!   pair with `tokio` is `tokio-tungstenite`, a new dependency — forbidden
//!   here. So the relay is one thread per accepted connection doing a polled
//!   duplex loop (25 ms read timeouts, the [`TUNNEL_TICK`] const), the same
//!   pattern as `rust/voice/stt.rs`. Each direction may therefore add up to one
//!   tick of latency when the other direction is mid-wait; byte order, chunk
//!   boundaries and teardown semantics are unchanged. `tungstenite` documents
//!   `WouldBlock` resumption as supported (`protocol/mod.rs:302`), and its
//!   frame codec keeps a partially read header/payload across calls
//!   (`protocol/frame/mod.rs:189`), so a polled read never loses a frame.
//! * **Egress proxy and mTLS are not ported.** `relay.ts:362-373` upgrades
//!   through `getWebSocketProxyAgent(wsUrl)` / `getWebSocketProxyUrl(wsUrl)`
//!   and `getWebSocketTLSOptions()` (`src/utils/proxy.ts`, `src/utils/mtls.ts`)
//!   because a CCR container's direct egress is blocked (`relay.ts:24-30`).
//!   `tungstenite::connect` dials the URI host directly with webpki roots, so a
//!   CCR deployment that requires the egress gateway is NOT reachable from
//!   this module yet: [`dial_websocket`] is the single call site that would
//!   need a proxy-CONNECT dialer, and the proxy URL resolver it needs is
//!   private in `rust/api.rs` (`proxy_env_var`, `:6703-6760`). Recorded, not
//!   silent.
//! * **`prctl(PR_SET_DUMPABLE, 0)` is Linux-only in legacy too**
//!   (`upstreamproxy.ts:225-227` returns early off Linux), so this
//!   Windows-only crate has nothing to call. See [`init_upstream_proxy`]'s doc
//!   comment for what that step was protecting.
//! * **`getUpstreamProxyEnv`'s inherited-passthrough leg is kept verbatim**
//!   (`upstreamproxy.ts:161-184`): a child CLI process cannot re-initialize the
//!   relay (the parent unlinked the token), so when `HTTPS_PROXY` and
//!   `SSL_CERT_FILE` are both set it forwards those vars to its own children.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{ClientRequestBuilder, Message};

use crate::diagnostics::DebugLogLevel;

/// `SESSION_TOKEN_PATH` (`upstreamproxy.ts:31`).
pub const SESSION_TOKEN_PATH: &str = "/run/ccr/session_token";

/// Session-ingress credentials are short bearer values (normally a JWT), but
/// the token path is an explicit local input. Keep a generous compatibility
/// margin while preventing an unexpectedly large file from being copied into
/// the process heap during startup.
const MAX_SESSION_TOKEN_BYTES: u64 = 1024 * 1024;

/// `SYSTEM_CA_BUNDLE` (`upstreamproxy.ts:32`).
pub const SYSTEM_CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// `MAX_CHUNK_BYTES` (`relay.ts:51`): the Envoy per-request buffer cap, so a
/// single WebSocket message never exceeds what the ingress will forward.
pub const MAX_CHUNK_BYTES: usize = 512 * 1024;

/// `PING_INTERVAL_MS` (`relay.ts:54`): the sidecar idle timeout is 50 s, so the
/// application-level keepalive must land well inside it.
pub const PING_INTERVAL: Duration = Duration::from_secs(30);

/// The `st.connectBuf.length > 8192` guard (`relay.ts:311`): a client that
/// never sends CRLFCRLF must not grow the buffer without bound.
pub const MAX_CONNECT_HEAD_BYTES: usize = 8192;

/// `fetch` timeout in `downloadCaBundle` (`upstreamproxy.ts:264`): "a hung
/// endpoint would block CLI startup forever. 5s is generous for a small PEM."
pub const CA_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Poll interval of the accept loop. The listener is non-blocking so
/// [`UpstreamProxyRelay::stop`] can interrupt it; legacy's `server.close()`
/// does the same job from the event loop.
const ACCEPT_POLL: Duration = Duration::from_millis(20);

/// Read timeout of one duplex tick. See the module note on the event-loop
/// divergence: 25 ms is the value `rust/voice/stt.rs` uses for the same reason.
const TUNNEL_TICK: Duration = Duration::from_millis(25);

/// Upstream-protocol tag byte: `(1 << 3) | 2` = field 1, wire type 2
/// (length-delimited), for `message UpstreamProxyChunk { bytes data = 1; }`
/// (`relay.ts:59-61`).
const CHUNK_DATA_TAG: u8 = 0x0a;

/// `relay.ts:312`.
const BAD_REQUEST_RESPONSE: &[u8] = b"HTTP/1.1 400 Bad Request\r\n\r\n";

/// `relay.ts:321`.
const METHOD_NOT_ALLOWED_RESPONSE: &[u8] = b"HTTP/1.1 405 Method Not Allowed\r\n\r\n";

/// `relay.ts:416`. Only ever written before the tunnel is established
/// (`relay.ts:120-123`: after that a plaintext 502 would corrupt the client's
/// TLS stream).
const BAD_GATEWAY_RESPONSE: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\n\r\n";

/// `NO_PROXY_LIST` (`upstreamproxy.ts:37-63`), byte-identical and in order.
///
/// Hosts the proxy must NOT intercept: loopback, RFC1918, the IMDS range, and
/// the package registries + GitHub that CCR containers already reach directly
/// (mirrors `airlock/scripts/sandbox-shell-ccr.sh`). The three `anthropic.com`
/// spellings exist because NO_PROXY parsing differs across runtimes
/// (`upstreamproxy.ts:45-50`): `*.anthropic.com` is the Bun/curl/Go glob,
/// `.anthropic.com` the Python suffix form, and the apex covers the rest.
pub const NO_PROXY_LIST: &str = "localhost,127.0.0.1,::1,169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,anthropic.com,.anthropic.com,*.anthropic.com,github.com,api.github.com,*.github.com,*.githubusercontent.com,registry.npmjs.org,pypi.org,files.pythonhosted.org,index.crates.io,proxy.golang.org";

/// The eight keys `getUpstreamProxyEnv` can emit (`upstreamproxy.ts:169-178`
/// for the inherited leg, `:189-198` for the enabled one).
const PROXY_ENV_KEYS: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

// ---------------------------------------------------------------------------
// UpstreamProxyChunk protobuf codec (relay.ts:57-105)
// ---------------------------------------------------------------------------

/// `encodeChunk` (`relay.ts:66-81`).
///
/// `protobufjs` would be the general answer; for a single-field bytes message
/// the hand encoding is a dozen lines and keeps a runtime dep out of the hot
/// path — legacy's rationale, and it applies here even more directly.
pub fn encode_chunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 6);
    out.push(CHUNK_DATA_TAG);
    write_varint(&mut out, data.len() as u64);
    out.extend_from_slice(data);
    out
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value > 0x7f {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    // Always at least one byte, including for a zero-length chunk: the
    // keepalive frame is `0a 00`, exactly what `encodeChunk(new Uint8Array(0))`
    // emits (`relay.ts:432`).
    out.push(value as u8);
}

/// `decodeChunk` (`relay.ts:87-103`): the `data` field, or `None` if malformed.
///
/// Two legacy behaviours are preserved on purpose, because the server side is
/// the producer and this decoder must agree with it:
///
/// * an empty buffer decodes to an empty payload (keepalive semantics,
///   `relay.ts:88`);
/// * trailing bytes after the declared field are ignored rather than rejected
///   (`relay.ts:102` returns `buf.subarray(i, i + len)`), and an unterminated
///   varint leaves `len` at whatever was accumulated — so `[0x0a, 0x80]`
///   decodes to an empty payload instead of failing. Recorded as a legacy
///   quirk, not a defect this port is entitled to change while the same
///   server adapter serves both.
///
/// One arithmetic divergence: legacy's `<<` is a 32-bit JS shift, so a
/// declared length ≥ 2^32 wraps and can slice a bogus short frame; this port
/// uses `usize` and reports such a frame as truncated (`None`). No real frame
/// reaches that size — [`MAX_CHUNK_BYTES`] caps what either side sends.
pub fn decode_chunk(buf: &[u8]) -> Option<Vec<u8>> {
    if buf.is_empty() {
        return Some(Vec::new());
    }
    if buf[0] != CHUNK_DATA_TAG {
        return None;
    }
    let mut len: usize = 0;
    let mut shift: u32 = 0;
    let mut index = 1usize;
    while index < buf.len() {
        let byte = buf[index];
        len |= usize::from(byte & 0x7f) << shift;
        index += 1;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        // `relay.ts:99-100`: more than four continuation bytes is not a length.
        if shift > 28 {
            return None;
        }
    }
    let end = index.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    Some(buf[index..end].to_vec())
}

// ---------------------------------------------------------------------------
// CONNECT request parsing (relay.ts:295-342)
// ---------------------------------------------------------------------------

/// The outcome of feeding accumulated client bytes to [`parse_connect`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectStage {
    /// No CRLFCRLF yet; keep accumulating (`relay.ts:308-316`).
    NeedMore,
    /// No CRLFCRLF within [`MAX_CONNECT_HEAD_BYTES`] (`relay.ts:310-315`).
    TooLarge,
    /// The header block ended but the request line is not `CONNECT <auth>
    /// HTTP/1.x` (`relay.ts:319-324`).
    MethodNotAllowed,
    /// A complete CONNECT: the raw request line plus any bytes that arrived
    /// after the header block, which the caller forwards once the tunnel is
    /// open (`relay.ts:325-332`).
    Complete { line: String, trailing: Vec<u8> },
}

/// `firstLine.match(/^CONNECT\s+(\S+)\s+HTTP\/1\.[01]$/i)` (`relay.ts:319`),
/// returning the captured authority (`host:port`, or an absolute-form URI —
/// both are `\S+`).
///
/// Hand-written rather than a regex so the predicate is a pure, allocation-free
/// function of the line. `\s` in JavaScript is Unicode White_Space plus the
/// line terminators, which is `char::is_whitespace` here; `/i` is
/// `eq_ignore_ascii_case`; and without the `m` flag `$` is end-of-input, so the
/// version suffix must end the line.
pub fn parse_connect_line(line: &str) -> Option<&str> {
    // `/i` applies to the whole literal, so the method token may be spelled in
    // any case; `split_at_checked` keeps a short line from panicking on the
    // slice (a 3-byte line simply is not a CONNECT).
    let (method, after_method) = line.split_at_checked(7)?;
    if !method.eq_ignore_ascii_case("CONNECT") {
        return None;
    }
    // `\s+` after the method: at least one, and drop them all.
    let authority_start = after_method.find(|c: char| !c.is_whitespace())?;
    if authority_start == 0 {
        return None;
    }
    let rest = &after_method[authority_start..];
    // `(\S+)`: the authority is one whitespace-free run.
    let authority_end = rest.find(char::is_whitespace)?;
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let tail = &rest[authority_end..];
    let version_start = tail.find(|c: char| !c.is_whitespace())?;
    if version_start == 0 {
        return None;
    }
    let version = &tail[version_start..];
    if version.eq_ignore_ascii_case("HTTP/1.0") || version.eq_ignore_ascii_case("HTTP/1.1") {
        Some(authority)
    } else {
        None
    }
}

/// The phase-1 half of `handleData` (`relay.ts:306-333`): has the CONNECT
/// request arrived, and is it one this relay answers?
pub fn parse_connect(buf: &[u8]) -> ConnectStage {
    let Some(header_end) = find_header_end(buf) else {
        return if buf.len() > MAX_CONNECT_HEAD_BYTES {
            ConnectStage::TooLarge
        } else {
            ConnectStage::NeedMore
        };
    };
    // `Buffer.subarray(0, headerEnd).toString('utf8')` (`relay.ts:317`): invalid
    // UTF-8 becomes U+FFFD, which no request line can match.
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let line = head.split("\r\n").next().unwrap_or("").to_owned();
    if parse_connect_line(&line).is_none() {
        return ConnectStage::MethodNotAllowed;
    }
    ConnectStage::Complete {
        line,
        trailing: buf[header_end + 4..].to_vec(),
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

// ---------------------------------------------------------------------------
// UpstreamProxyState, the gate, and the env map (upstreamproxy.ts:65-204)
// ---------------------------------------------------------------------------

/// `UpstreamProxyState` (`upstreamproxy.ts:65-71`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpstreamProxyState {
    pub enabled: bool,
    pub port: Option<u16>,
    pub ca_bundle_path: Option<PathBuf>,
}

/// Why the proxy is (not) allowed to start. `initUpstreamProxy`'s three early
/// returns (`upstreamproxy.ts:85-103`) plus the token-file check, split out so
/// the decision is testable without touching the process environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyGate {
    Enabled {
        session_id: String,
    },
    /// `isEnvTruthy(CLAUDE_CODE_REMOTE)` is false (`:85`).
    RemoteNotSet,
    /// `isEnvTruthy(CCR_UPSTREAM_PROXY_ENABLED)` is false (`:92`).
    FeatureOff,
    /// `CLAUDE_CODE_REMOTE_SESSION_ID` is unset (`:96-103`).
    MissingSessionId,
}

/// The pure half of `initUpstreamProxy`'s gate (`upstreamproxy.ts:85-103`).
pub fn proxy_gate(lookup: impl Fn(&str) -> Option<String>) -> ProxyGate {
    let truthy =
        |name: &str| lookup(name).is_some_and(|value| crate::config::is_env_truthy(&value));
    if !truthy("CLAUDE_CODE_REMOTE") {
        return ProxyGate::RemoteNotSet;
    }
    if !truthy("CCR_UPSTREAM_PROXY_ENABLED") {
        return ProxyGate::FeatureOff;
    }
    match lookup("CLAUDE_CODE_REMOTE_SESSION_ID") {
        Some(session_id) if !session_id.is_empty() => ProxyGate::Enabled { session_id },
        _ => ProxyGate::MissingSessionId,
    }
}

/// `getUpstreamProxyEnv` (`upstreamproxy.ts:160-199`) as a pure function.
///
/// Enabled: `HTTPS_PROXY`/`https_proxy` point at the local relay and the four
/// CA-bundle vars point at the concatenated bundle. HTTPS **only** — the relay
/// handles CONNECT and nothing else, so routing plain HTTP through it would
/// just fail the request with the 405 at [`METHOD_NOT_ALLOWED_RESPONSE`]
/// (`upstreamproxy.ts:186-188`).
///
/// Disabled: legacy's inherited-passthrough leg (`:161-184`). A child CLI
/// process cannot re-initialize the relay because the parent unlinked the
/// token, but the parent's relay is still listening on `127.0.0.1:<port>`, so
/// when both `HTTPS_PROXY` and `SSL_CERT_FILE` are inherited, the non-empty
/// ones among [`PROXY_ENV_KEYS`] are passed through.
///
/// The result is a `BTreeMap`, so keys are ordered rather than in legacy's
/// insertion order. `subprocessEnv()` spreads the object into a command's
/// environment, where ordering carries no meaning.
pub fn upstream_proxy_env(
    state: &UpstreamProxyState,
    lookup: impl Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    // `!state.port` in JS is also false for port 0, hence the `!= 0` leg.
    let ready =
        state.enabled && state.port.is_some_and(|port| port != 0) && state.ca_bundle_path.is_some();
    let mut env = BTreeMap::new();
    if !ready {
        let inherited_proxy = lookup("HTTPS_PROXY").filter(|value| !value.is_empty());
        let inherited_ca = lookup("SSL_CERT_FILE").filter(|value| !value.is_empty());
        if inherited_proxy.is_some() && inherited_ca.is_some() {
            for key in PROXY_ENV_KEYS {
                if let Some(value) = lookup(key).filter(|value| !value.is_empty()) {
                    env.insert(key.to_owned(), value);
                }
            }
        }
        return env;
    }
    let port = state.port.unwrap_or_default();
    let ca_bundle_path = state
        .ca_bundle_path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let proxy_url = format!("http://127.0.0.1:{port}");
    for key in ["HTTPS_PROXY", "https_proxy"] {
        env.insert(key.to_owned(), proxy_url.clone());
    }
    for key in ["NO_PROXY", "no_proxy"] {
        env.insert(key.to_owned(), NO_PROXY_LIST.to_owned());
    }
    for key in [
        "SSL_CERT_FILE",
        "NODE_EXTRA_CA_CERTS",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
    ] {
        env.insert(key.to_owned(), ca_bundle_path.clone());
    }
    env
}

// ---------------------------------------------------------------------------
// CA bundle + URL derivation (upstreamproxy.ts:114-133, :254-285)
// ---------------------------------------------------------------------------

/// `baseUrl.replace(/^http/, 'ws') + '/v1/code/upstreamproxy/ws'`
/// (`upstreamproxy.ts:133`). Anchored prefix replace: `https://` becomes
/// `wss://`, `http://` becomes `ws://`, anything else is left alone and still
/// gets the path.
pub fn ws_url(base_url: &str) -> String {
    match base_url.strip_prefix("http") {
        Some(rest) => format!("ws{rest}/v1/code/upstreamproxy/ws"),
        None => format!("{base_url}/v1/code/upstreamproxy/ws"),
    }
}

/// `${baseUrl}/v1/code/upstreamproxy/ca-cert` (`upstreamproxy.ts:261`).
pub fn ca_cert_url(base_url: &str) -> String {
    format!("{base_url}/v1/code/upstreamproxy/ca-cert")
}

/// `systemCa + '\n' + ccrCa` (`upstreamproxy.ts:274-276`). A missing or
/// unreadable system bundle contributed `''` in legacy (`.catch(() => '')`), so
/// the separator still leads.
pub fn ca_bundle_contents(system_ca: Option<&str>, ccr_ca: &str) -> String {
    format!("{}\n{ccr_ca}", system_ca.unwrap_or(""))
}

// ---------------------------------------------------------------------------
// Process state (upstreamproxy.ts:71, :202-204)
// ---------------------------------------------------------------------------

static STATE: Mutex<UpstreamProxyState> = Mutex::new(UpstreamProxyState {
    enabled: false,
    port: None,
    ca_bundle_path: None,
});

static RELAY: Mutex<Option<UpstreamProxyRelay>> = Mutex::new(None);

fn state_lock() -> std::sync::MutexGuard<'static, UpstreamProxyState> {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The current state, a copy. This is what the startup patch logs or asserts
/// on where legacy reads its module-level `state`.
pub fn state() -> UpstreamProxyState {
    state_lock().clone()
}

/// `getUpstreamProxyEnv()` (`upstreamproxy.ts:160`) over the process state and
/// the real environment. This is the function `subprocessEnv()` must consult —
/// see this lane's wiring patch.
pub fn get_upstream_proxy_env() -> BTreeMap<String, String> {
    let state = state();
    upstream_proxy_env(&state, |name| std::env::var(name).ok())
}

/// `resetUpstreamProxyForTests` (`upstreamproxy.ts:202-204`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reset_for_tests() {
    *state_lock() = UpstreamProxyState::default();
    stop_relay();
}

/// `registerCleanup(async () => relay.stop())` (`upstreamproxy.ts:135`): the
/// shutdown hook. Idempotent; a no-op when no relay ever started.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn stop_relay() {
    let mut guard = RELAY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(mut relay) = guard.take() {
        relay.stop();
    }
}

// ---------------------------------------------------------------------------
// initUpstreamProxy (upstreamproxy.ts:79-153)
// ---------------------------------------------------------------------------

/// The overridable paths of `initUpstreamProxy(opts)` (`upstreamproxy.ts:79-84`)
/// — "for tests; production uses the defaults".
#[derive(Clone, Debug)]
pub struct InitOptions {
    pub token_path: PathBuf,
    pub system_ca_path: PathBuf,
    pub ca_bundle_path: PathBuf,
    /// `opts.ccrBaseUrl`; when `None`, `ANTHROPIC_BASE_URL` then
    /// `https://api.anthropic.com` (`upstreamproxy.ts:118-121`). That chain is
    /// deliberate: `getOauthConfig()` is wrong here because it keys off
    /// `USER_TYPE` + `USE_{LOCAL,STAGING}_OAUTH`, none of which the container
    /// sets, so it always returned the prod URL and the CA fetch 404'd.
    pub ccr_base_url: Option<String>,
}

impl InitOptions {
    /// Production defaults: `/run/ccr/session_token`, the Debian system bundle,
    /// and `~/.ccr/ca-bundle.crt` (`upstreamproxy.ts:105-123`).
    pub fn from_env() -> Self {
        let ca_bundle_path = crate::config::home_dir()
            .map(|home| home.join(".ccr").join("ca-bundle.crt"))
            .unwrap_or_else(|| PathBuf::from(".ccr").join("ca-bundle.crt"));
        Self {
            token_path: PathBuf::from(SESSION_TOKEN_PATH),
            system_ca_path: PathBuf::from(SYSTEM_CA_BUNDLE),
            ca_bundle_path,
            ccr_base_url: None,
        }
    }
}

/// `initUpstreamProxy()` (`upstreamproxy.ts:79-153`). Called once at startup.
///
/// Every step fails open (`upstreamproxy.ts:16-17`): "any error logs a warning
/// and disables the proxy. A broken proxy setup must never break an
/// otherwise-working session." The return value is the resulting state, so the
/// caller can tell "disabled" from "enabled on port N".
///
/// Not ported, with the reason: `setNonDumpable()` (`:112`, `:220-252`) calls
/// `prctl(PR_SET_DUMPABLE, 0)` through `bun:ffi` to block a same-UID
/// `gdb -p $PPID` from scraping the token out of the heap. Legacy returns early
/// when `process.platform !== 'linux'`, and this crate is Windows-only
/// (`rust/main.rs:1-2`), so there is nothing to call — the security step is
/// absent rather than approximated, and the token is unlinked as soon as the
/// listener is up.
pub fn init_upstream_proxy() -> UpstreamProxyState {
    init_upstream_proxy_with(&InitOptions::from_env())
}

/// [`init_upstream_proxy`] with explicit paths (legacy's `opts`).
pub fn init_upstream_proxy_with(options: &InitOptions) -> UpstreamProxyState {
    let gate = proxy_gate(|name| std::env::var(name).ok());
    let session_id = match gate {
        ProxyGate::Enabled { session_id } => session_id,
        ProxyGate::RemoteNotSet | ProxyGate::FeatureOff => return state(),
        ProxyGate::MissingSessionId => {
            warn("[upstreamproxy] CLAUDE_CODE_REMOTE_SESSION_ID unset; proxy disabled");
            return state();
        }
    };
    let Some(token) = read_token(&options.token_path) else {
        debug("[upstreamproxy] no session token file; proxy disabled");
        return state();
    };
    let base_url = options
        .ccr_base_url
        .clone()
        .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://api.anthropic.com".to_owned());
    if !download_ca_bundle(&base_url, &options.system_ca_path, &options.ca_bundle_path) {
        return state();
    }
    let relay = match UpstreamProxyRelay::start(&ws_url(&base_url), &session_id, &token) {
        Ok(relay) => relay,
        Err(error) => {
            warn(&format!(
                "[upstreamproxy] relay start failed: {error}; proxy disabled"
            ));
            return state();
        }
    };
    let port = relay.port;
    let next = UpstreamProxyState {
        enabled: true,
        port: Some(port),
        ca_bundle_path: Some(options.ca_bundle_path.clone()),
    };
    {
        let mut guard = RELAY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut previous) = guard.replace(relay) {
            previous.stop();
        }
    }
    *state_lock() = next.clone();
    debug(&format!("[upstreamproxy] enabled on 127.0.0.1:{port}"));
    // Only unlink after the listener is up (`upstreamproxy.ts:138-144`): if the
    // CA download or listen() failed, a supervisor restart can retry with the
    // token still on disk.
    if let Err(error) = std::fs::remove_file(&options.token_path) {
        warn(&format!(
            "[upstreamproxy] token file unlink failed: {error}"
        ));
    }
    next
}

/// `readToken` (`upstreamproxy.ts:206-218`): the trimmed first value, or `None`
/// when the file is missing (ENOENT is the expected case, not a warning).
fn read_token(path: &Path) -> Option<String> {
    match read_token_bytes(path) {
        Ok(raw) => {
            let token = String::from_utf8_lossy(&raw);
            let token = token.trim();
            (!token.is_empty()).then(|| token.to_owned())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            warn(&format!("[upstreamproxy] token read failed: {error}"));
            None
        }
    }
}

/// Read the token through one opened handle, checking both the initial
/// metadata and the bytes actually consumed. The extra byte detects a file
/// that grows after the metadata snapshot without allocating an unbounded
/// buffer.
fn read_token_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session token path is not a regular file",
        ));
    }
    if metadata.len() > MAX_SESSION_TOKEN_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session token file exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(MAX_SESSION_TOKEN_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SESSION_TOKEN_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session token file grew past its size limit while being read",
        ));
    }
    Ok(bytes)
}

const MAX_CA_CERT_BYTES: usize = 1024 * 1024;

/// `downloadCaBundle` (`upstreamproxy.ts:254-285`): fetch the CCR CA, append it
/// to the system bundle, write the result. `false` on any failure, which
/// disables the proxy (fail open).
fn download_ca_bundle(base_url: &str, system_ca_path: &Path, out_path: &Path) -> bool {
    download_ca_bundle_with_timeout(base_url, system_ca_path, out_path, CA_FETCH_TIMEOUT)
}

fn download_ca_bundle_with_timeout(
    base_url: &str,
    system_ca_path: &Path,
    out_path: &Path,
    timeout: Duration,
) -> bool {
    let client = match reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            warn(&format!(
                "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
            ));
            return false;
        }
    };
    let response = match crate::transport_deadline::send_with_response_deadline(
        client.get(ca_cert_url(base_url)),
        crate::transport_deadline::BlockingResponseDeadline::Aggregate(timeout),
    ) {
        Ok(response) => response,
        Err(error) => {
            warn(&format!(
                "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
            ));
            return false;
        }
    };
    if !response.status().is_success() {
        warn(&format!(
            "[upstreamproxy] ca-cert fetch {}; proxy disabled",
            response.status().as_u16()
        ));
        return false;
    }
    let ccr_ca = {
        use std::io::Read as _;

        if response
            .content_length()
            .is_some_and(|length| length > MAX_CA_CERT_BYTES as u64)
        {
            warn(&format!(
                "[upstreamproxy] ca-cert exceeds {MAX_CA_CERT_BYTES} bytes; proxy disabled"
            ));
            return false;
        }
        let mut bytes = Vec::new();
        if let Err(error) = response
            .take(MAX_CA_CERT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
        {
            warn(&format!(
                "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
            ));
            return false;
        }
        if bytes.len() > MAX_CA_CERT_BYTES {
            warn(&format!(
                "[upstreamproxy] ca-cert exceeds {MAX_CA_CERT_BYTES} bytes; proxy disabled"
            ));
            return false;
        }
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                warn(&format!(
                    "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
                ));
                return false;
            }
        }
    };
    let system_ca = std::fs::read_to_string(system_ca_path).ok();
    let contents = ca_bundle_contents(system_ca.as_deref(), &ccr_ca);
    if let Some(parent) = out_path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            warn(&format!(
                "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
            ));
            return false;
        }
    }
    if let Err(error) = std::fs::write(out_path, contents) {
        warn(&format!(
            "[upstreamproxy] ca-cert download failed: {error}; proxy disabled"
        ));
        return false;
    }
    true
}

fn debug(message: &str) {
    crate::log_debug(message);
}

fn warn(message: &str) {
    crate::diagnostics::log_for_debugging(message, DebugLogLevel::Warn);
}

// ---------------------------------------------------------------------------
// The relay (relay.ts:105-455)
// ---------------------------------------------------------------------------

type WsSocket = tungstenite::WebSocket<MaybeTlsStream<TcpStream>>;

struct RelayConfig {
    ws_url: String,
    /// `Basic base64(sessionId:token)` — rides INSIDE the tunneled CONNECT
    /// (`relay.ts:160-161`, `:383`).
    proxy_authorization: String,
    /// `Bearer <token>` on the upgrade itself: "WS upgrade itself is
    /// auth-gated (proto authn: PRIVATE_API) — the gateway wants the
    /// session-ingress JWT on the upgrade request, separate from the
    /// Proxy-Authorization that rides inside the tunneled CONNECT"
    /// (`relay.ts:162-165`).
    ws_authorization: String,
}

/// `UpstreamProxyRelay` (`relay.ts:105-108`): the ephemeral port bound on
/// `127.0.0.1` plus a stop function.
pub struct UpstreamProxyRelay {
    pub port: u16,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl UpstreamProxyRelay {
    /// `startUpstreamProxyRelay` (`relay.ts:155-174`), Node path: bind
    /// `127.0.0.1:0` and serve until stopped (`relay.ts:245-289`). The Bun
    /// branch (`:176-241`) exists only because Bun's `sock.write()` drops the
    /// tail of a partial write; `TcpStream::write_all` has no such defect, so
    /// there is one implementation here.
    pub fn start(ws_url: &str, session_id: &str, token: &str) -> io::Result<Self> {
        let credentials = format!("{session_id}:{token}");
        let config = RelayConfig {
            ws_url: ws_url.to_owned(),
            proxy_authorization: format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(credentials)
            ),
            ws_authorization: format!("Bearer {token}"),
        };
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let accept_stop = Arc::clone(&stop);
        let accept_thread = thread::Builder::new()
            .name("upstreamproxy-accept".to_owned())
            .spawn(move || accept_loop(listener, config, accept_stop))?;
        debug(&format!(
            "[upstreamproxy] relay listening on 127.0.0.1:{port}"
        ));
        Ok(Self {
            port,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    /// `relay.stop()` / `server.close()` (`relay.ts:239`, `:285`). The accept
    /// thread polls its stop flag, so this returns promptly; in-flight tunnels
    /// observe the same flag on their next tick.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for UpstreamProxyRelay {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, config: RelayConfig, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let config = RelayConfig {
                    ws_url: config.ws_url.clone(),
                    proxy_authorization: config.proxy_authorization.clone(),
                    ws_authorization: config.ws_authorization.clone(),
                };
                let stop = Arc::clone(&stop);
                // One thread per client: a CCR session drives curl/gh/kubectl,
                // so the fan-out is small and a thread makes the duplex loop
                // readable. Legacy's socket callbacks are the same model
                // without the stack.
                let _ = thread::Builder::new()
                    .name("upstreamproxy-conn".to_owned())
                    .spawn(move || handle_client(stream, &config, &stop));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
            }
            // `relay.ts:230-233`, `:269-272`: a client socket error is logged
            // and the connection is dropped, never propagated.
            Err(error) => {
                debug(&format!("[upstreamproxy] client socket error: {error}"));
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

/// The shared per-connection driver: `handleData` (`relay.ts:295-342`), then
/// `openTunnel` (`:344-428`).
fn handle_client(mut stream: TcpStream, config: &RelayConfig, stop: &AtomicBool) {
    let mut buffer = Vec::new();
    let mut scratch = [0u8; MAX_CONNECT_HEAD_BYTES];
    let (line, pending) = loop {
        match stream.read(&mut scratch) {
            // The peer closed before finishing the request: legacy's socket
            // `close` -> `cleanupConn` (`relay.ts:268`), nothing to answer.
            Ok(0) => return,
            Ok(read) => {
                buffer.extend_from_slice(&scratch[..read]);
                match parse_connect(&buffer) {
                    ConnectStage::NeedMore => continue,
                    ConnectStage::TooLarge => {
                        let _ = stream.write_all(BAD_REQUEST_RESPONSE);
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    ConnectStage::MethodNotAllowed => {
                        let _ = stream.write_all(METHOD_NOT_ALLOWED_RESPONSE);
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                    ConnectStage::Complete { line, trailing } => break (line, trailing),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                debug(&format!("[upstreamproxy] client socket error: {error}"));
                return;
            }
        }
    };

    let mut socket = match dial_websocket(&config.ws_url, &config.ws_authorization) {
        Ok(socket) => socket,
        Err(error) => {
            // `relay.ts:410-420`: the upgrade failed, so nothing has been
            // tunnelled and a plaintext 502 is still safe to write.
            debug(&format!("[upstreamproxy] ws error: {error}"));
            let _ = stream.write_all(BAD_GATEWAY_RESPONSE);
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    };

    // First chunk carries the CONNECT line plus Proxy-Authorization so the
    // server can auth the tunnel and know the target host:port
    // (`relay.ts:378-384`). The server answers with its own `HTTP/1.1 200`
    // over the tunnel; this side only pipes bytes and never parses it.
    let head = format!(
        "{line}\r\nProxy-Authorization: {}\r\n\r\n",
        config.proxy_authorization
    );
    let mut established = false;
    if socket
        .send(Message::Binary(encode_chunk(head.as_bytes()).into()))
        .is_err()
        || !forward_to_ws(&mut socket, &pending)
    {
        debug("[upstreamproxy] ws error: cannot send the CONNECT head");
        let _ = stream.write_all(BAD_GATEWAY_RESPONSE);
    } else {
        set_read_timeout(&mut socket, TUNNEL_TICK);
        if let Err(error) = stream.set_read_timeout(Some(TUNNEL_TICK)) {
            debug(&format!(
                "[upstreamproxy] client read timeout not set: {error}"
            ));
        }
        tunnel(&mut stream, &mut socket, stop, &mut established);
    }
    let _ = socket.close(None);
    let _ = stream.shutdown(Shutdown::Both);
}

/// `openTunnel`'s two message handlers (`relay.ts:378-427`) plus the
/// client-to-WS pump, as one polled duplex loop.
fn tunnel(
    client: &mut TcpStream,
    socket: &mut WsSocket,
    stop: &AtomicBool,
    established: &mut bool,
) {
    let mut next_keepalive = Instant::now() + PING_INTERVAL;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // WS -> client (`relay.ts:398-408`).
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                if !deliver(client, &bytes, established) {
                    return;
                }
            }
            Ok(Message::Text(text)) => {
                if !deliver(client, text.as_str().as_bytes(), established) {
                    return;
                }
            }
            // tungstenite queues the pong itself; `flush` drives it out.
            Ok(Message::Ping(_)) => {
                let _ = socket.flush();
            }
            Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
            // `relay.ts:422-427` (onclose): end the client, no 502.
            Ok(Message::Close(_))
            | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return;
            }
            Err(error) if is_ws_poll_timeout(&error) => {}
            Err(error) => {
                // `relay.ts:410-420`: log, write the 502 only while the tunnel
                // is still plaintext, then close.
                debug(&format!("[upstreamproxy] ws error: {error}"));
                if !*established {
                    let _ = client.write_all(BAD_GATEWAY_RESPONSE);
                }
                return;
            }
        }
        // client -> WS (`relay.ts:335-341`).
        match client.read(&mut buffer) {
            // Peer FIN. Legacy has no half-close forwarding either: the client
            // socket's `close` event runs `cleanupConn`, which closes the WS
            // (`relay.ts:268`, `:444-455`).
            Ok(0) => return,
            Ok(read) => {
                if !forward_to_ws(socket, &buffer[..read]) {
                    return;
                }
            }
            Err(error) if is_poll_timeout(&error) => {}
            Err(error) => {
                debug(&format!("[upstreamproxy] client socket error: {error}"));
                return;
            }
        }
        // `sendKeepalive` (`relay.ts:430-434`): an empty chunk is an
        // application-level keepalive the server can ignore. Legacy's
        // `setInterval` had no readiness check beyond `readyState === OPEN`;
        // a closed socket reports that through `send`'s error.
        if Instant::now() >= next_keepalive {
            if socket
                .send(Message::Binary(encode_chunk(&[]).into()))
                .is_err()
            {
                return;
            }
            next_keepalive = Instant::now() + PING_INTERVAL;
        }
    }
}

/// `ws.onmessage` (`relay.ts:398-408`): decode, and forward a non-empty
/// payload. A zero-length payload is the server's keepalive, and it does not
/// count as `established` — legacy's `payload && payload.length > 0` guard.
fn deliver(client: &mut TcpStream, frame: &[u8], established: &mut bool) -> bool {
    let Some(payload) = decode_chunk(frame) else {
        return true;
    };
    if payload.is_empty() {
        return true;
    }
    *established = true;
    client.write_all(&payload).is_ok()
}

/// `forwardToWs` (`relay.ts:436-442`): slice to [`MAX_CHUNK_BYTES`] and wrap
/// each slice in its own chunk. `false` means the socket is gone.
fn forward_to_ws(socket: &mut WsSocket, data: &[u8]) -> bool {
    for slice in data.chunks(MAX_CHUNK_BYTES) {
        if socket
            .send(Message::Binary(encode_chunk(slice).into()))
            .is_err()
        {
            return false;
        }
    }
    true
}

/// The upgrade (`relay.ts:344-376`), minus the egress proxy and mTLS options
/// documented in the module header. `Content-Type: application/proto` is
/// load-bearing: `core/websocket/stream.go` picks JSON vs binary-proto from it
/// and defaults to JSON, which would `protojson.Unmarshal` these hand-encoded
/// chunks and fail silently with EOF (`relay.ts:352-355`).
fn dial_websocket(ws_url: &str, ws_authorization: &str) -> Result<WsSocket, String> {
    let uri: tungstenite::http::Uri = ws_url
        .parse()
        .map_err(|error| format!("invalid upstreamproxy WebSocket URL {ws_url}: {error}"))?;
    let request = ClientRequestBuilder::new(uri)
        .with_header("Content-Type", "application/proto")
        .with_header("Authorization", ws_authorization);
    let (mut socket, _response) = tungstenite::client::connect_with_config(
        request,
        Some(crate::remote_transport::bounded_ws_config()),
        crate::remote_transport::WS_MAX_REDIRECTS,
    )
    .map_err(|error| error.to_string())?;
    set_read_timeout(&mut socket, TUNNEL_TICK);
    Ok(socket)
}

/// A polled read needs a timeout, or `tunnel` would block until the peer
/// speaks. `MaybeTlsStream` is `#[non_exhaustive]`; native-tls is not enabled
/// by this crate's feature set, so `Plain` and `Rustls` are the only
/// constructible variants (the same match as `rust/voice/stt.rs:360-370`).
fn set_read_timeout(socket: &mut WsSocket, timeout: Duration) {
    let _ = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream.set_read_timeout(Some(timeout)),
        MaybeTlsStream::Rustls(stream) => stream.sock.set_read_timeout(Some(timeout)),
        _ => Ok(()),
    };
}

fn is_poll_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// `tungstenite::Error`'s wrapper around the same kinds. tungstenite only
/// surfaces a timed-out polled read as `Error::Io`, so anything else (a protocol
/// violation, a reset, a capacity breach) stays fatal for the tunnel.
fn is_ws_poll_timeout(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Io(error) if is_poll_timeout(error))
}

#[cfg(test)]
#[path = "../tests/upstream_proxy_deadline_regressions.rs"]
mod tests;

#[cfg(test)]
mod token_read_bounds_tests {
    use super::{MAX_SESSION_TOKEN_BYTES, read_token_bytes};
    use std::fs;

    #[test]
    fn token_reader_accepts_exact_limit() {
        let directory = tempfile::tempdir().expect("token directory");
        let path = directory.path().join("session-token");
        fs::write(&path, vec![b'x'; MAX_SESSION_TOKEN_BYTES as usize]).expect("write token");
        assert_eq!(
            read_token_bytes(&path)
                .expect("read exact-limit token")
                .len() as u64,
            MAX_SESSION_TOKEN_BYTES
        );
    }

    #[test]
    fn token_reader_rejects_oversized_file_before_reading() {
        let directory = tempfile::tempdir().expect("token directory");
        let path = directory.path().join("session-token");
        let file = fs::File::create(&path).expect("create token");
        file.set_len(MAX_SESSION_TOKEN_BYTES + 1)
            .expect("grow token");
        assert!(read_token_bytes(&path).is_err());
    }
}
