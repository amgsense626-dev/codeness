//! Blocking `voice_stream` WebSocket client (`src/services/voiceStreamSTT.ts`).
//!
//! Legacy's client is callback-driven on a Node `ws` socket; this one is a
//! pump the caller drives:
//!
//! * [`connect`] performs the upgrade with `Authorization`, `x-app: cli` and
//!   the CLI User-Agent, sets a 25 ms read timeout, and sends the initial
//!   `KeepAlive`.
//! * [`VoiceStream::send_audio`] writes one binary frame; after `CloseStream`
//!   it drops the chunk, as legacy does (`voiceStreamSTT.ts:210-219`).
//! * [`VoiceStream::poll`] drains whatever frames are available, emits
//!   [`VoiceEvent`]s, and sends a periodic `KeepAlive` every 8 s.
//! * [`VoiceStream::finalize`] sends `CloseStream` and waits for one of the
//!   four legacy resolution sources: a post-close `TranscriptEndpoint`, the
//!   1.5 s no-data timer, the 5 s safety timer, or the socket closing.
//!
//! No audio capture lives here: `SoX` / the native recorder / the microphone
//! permission probe are out of scope, so callers feed bytes themselves.
//!
//! The User-Agent template is duplicated from `crate::api::user_agent_with`
//! (private to that module) rather than widening it. Legacy's voice client
//! sends `getUserAgent()` (`src/utils/http.ts:18-35`), whose `claude-cli/`
//! prefix is load-bearing for server-side log filtering; the public
//! `crate::bootstrap_api::live_user_agent()` is the `claude-code/` bootstrap
//! agent and is not the same header.

use std::fmt::Write as _;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{ClientRequestBuilder, Message};

use crate::voice::protocol::{
    self, CLOSE_STREAM_MSG, KEEPALIVE_MSG, MAX_TRANSCRIPT_BYTES, ServerMessage,
    TranscriptAccumulator, TranscriptEvent,
};

/// `READ_TIMEOUT` for the polling read. Short enough that `poll` returns
/// promptly and the capture loop can stay responsive.
pub const READ_TIMEOUT: Duration = Duration::from_millis(25);

/// `KEEPALIVE_INTERVAL_MS` (`voiceStreamSTT.ts:26`).
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(8);

/// `FINALIZE_TIMEOUTS_MS.noData` (`voiceStreamSTT.ts:36`).
pub const NO_DATA_TIMEOUT: Duration = Duration::from_millis(1_500);

/// `FINALIZE_TIMEOUTS_MS.safety` (`voiceStreamSTT.ts:35`).
pub const SAFETY_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound DNS, TCP, TLS, and the HTTP upgrade as one deadline. TLS itself may
/// need a few round trips on a slow link, so this is deliberately larger than
/// the read timeout while still finite.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// After the caller's deadline expires, give the background connector enough
/// time to observe the socket timeout and release its resources.
const CONNECT_CLEANUP_GRACE: Duration = Duration::from_secs(1);

/// Bound one audio frame's allocation/copy. A capture frame is 3.2 KiB and a
/// replay frame is 32 KiB; anything larger is split rather than copied whole.
pub const MAX_AUDIO_FRAME_BYTES: usize = 1024 * 1024;

/// A server text/binary frame larger than this is treated as a protocol error
/// instead of being parsed into an unbounded transcript/event allocation.
pub const MAX_SERVER_MESSAGE_BYTES: usize = 256 * 1024;

/// Bound one `poll` call so a server that streams frames continuously cannot
/// monopolize the capture worker or grow the event queue without limit.
pub const MAX_FRAMES_PER_POLL: usize = 256;

/// Header values are ASCII tokens; reject anything that could split the
/// Authorization header before tungstenite sees it.
const MAX_TOKEN_BYTES: usize = 16 * 1024;

pub type WsSocket = tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Why `finalize` returned (`FinalizeSource`, `voiceStreamSTT.ts:48-53`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalizeSource {
    PostCloseStreamEndpoint,
    NoDataTimeout,
    SafetyTimeout,
    WsClose,
}

/// One observable protocol event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceEvent {
    Interim(String),
    Final(String),
    TranscriptError(String),
    ServerError(String),
    ReadError(String),
    Closed(Option<u16>),
}

/// A failed upgrade or transport setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
    /// The HTTP upgrade was answered with a non-101 status.
    UpgradeRejected { status: u16 },
    /// DNS, TLS, I/O or request-construction failure.
    Transport(String),
}

impl ConnectError {
    /// Legacy marks 4xx upgrades fatal (`voiceStreamSTT.ts:514-521`): the same
    /// token and TLS fingerprint will not start working on retry.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_client_error(&self) -> bool {
        matches!(self, Self::UpgradeRejected { status } if (400..500).contains(status))
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UpgradeRejected { status } => {
                write!(formatter, "WebSocket upgrade rejected with HTTP {status}")
            }
            Self::Transport(message) => {
                write!(formatter, "Voice stream connection error: {message}")
            }
        }
    }
}

impl std::error::Error for ConnectError {}

/// The blocking client handle.
pub struct VoiceStream {
    socket: WsSocket,
    accumulator: TranscriptAccumulator,
    events: Vec<VoiceEvent>,
    closed: bool,
    finalized: bool,
    saw_transcript_since_close: bool,
    saw_endpoint_since_close: bool,
    next_keepalive: Instant,
    keepalive_interval: Duration,
}

impl VoiceStream {
    /// The pending `take_pending` text, i.e. legacy's `accumulatedRef`.
    pub fn take_pending(&mut self) -> String {
        self.accumulator.take_pending()
    }

    /// Drain events produced by `finalize` (`poll` returns live ones).
    pub fn take_events(&mut self) -> Vec<VoiceEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn is_connected(&self) -> bool {
        !self.closed
    }

    /// Send one binary audio frame. Returns false when the chunk was dropped
    /// (not connected, already finalized, or the write failed) — legacy
    /// silently drops the first two and reports the last through `onError`.
    pub fn send_audio(&mut self, audio: &[u8]) -> bool {
        if self.closed || self.finalized {
            return false;
        }
        self.maybe_keepalive();
        if self.closed {
            return false;
        }
        if audio.is_empty() {
            return self.send_frame(audio);
        }
        for chunk in audio.chunks(MAX_AUDIO_FRAME_BYTES) {
            if !self.send_frame(chunk) {
                return false;
            }
        }
        true
    }

    fn send_frame(&mut self, audio: &[u8]) -> bool {
        match self.socket.send(Message::Binary(audio.to_vec().into())) {
            Ok(()) => true,
            Err(error) => {
                self.closed = true;
                self.events.push(VoiceEvent::ReadError(error.to_string()));
                false
            }
        }
    }

    /// Read everything currently available (bounded by [`READ_TIMEOUT`] for
    /// the final read) and send a keepalive when one is due.
    pub fn poll(&mut self) -> Vec<VoiceEvent> {
        let mut events = std::mem::take(&mut self.events);
        events.extend(self.pump());
        events
    }

    /// `connection.finalize()` (`voiceStreamSTT.ts:221-278`).
    ///
    /// Legacy defers the `CloseStream` send by one event-loop tick so queued
    /// native capture callbacks flush first. There is no capture callback
    /// queue in this port, so the control frame goes out immediately.
    pub fn finalize(&mut self) -> FinalizeSource {
        if self.finalized || self.closed {
            return FinalizeSource::WsClose;
        }
        let started = Instant::now();
        // A failed send means the socket is already gone; `pump` observes the
        // close and this still resolves through `WsClose`.
        let _ = self.socket.send(Message::Text(CLOSE_STREAM_MSG.into()));
        self.finalized = true;
        loop {
            let events = self.pump();
            self.events.extend(events);
            if self.saw_endpoint_since_close {
                return FinalizeSource::PostCloseStreamEndpoint;
            }
            if self.closed {
                return FinalizeSource::WsClose;
            }
            let elapsed = started.elapsed();
            if elapsed >= SAFETY_TIMEOUT {
                return FinalizeSource::SafetyTimeout;
            }
            if !self.saw_transcript_since_close && elapsed >= NO_DATA_TIMEOUT {
                return FinalizeSource::NoDataTimeout;
            }
        }
    }

    /// `connection.close()`: send a close frame and stop accepting frames.
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = self.socket.close(None);
    }

    fn maybe_keepalive(&mut self) {
        if self.closed || Instant::now() < self.next_keepalive {
            return;
        }
        if self
            .socket
            .send(Message::Text(KEEPALIVE_MSG.into()))
            .is_ok()
        {
            self.next_keepalive = Instant::now() + self.keepalive_interval;
        } else {
            self.closed = true;
        }
    }

    fn pump(&mut self) -> Vec<VoiceEvent> {
        let mut events = Vec::new();
        self.maybe_keepalive();
        if self.closed {
            return events;
        }
        for _ in 0..MAX_FRAMES_PER_POLL {
            match self.socket.read() {
                Ok(Message::Text(text)) if text.len() <= MAX_SERVER_MESSAGE_BYTES => {
                    self.handle_text(text.as_str(), &mut events);
                }
                Ok(Message::Text(text)) => {
                    self.close_oversized_message(text.len(), &mut events);
                    break;
                }
                Ok(Message::Binary(bytes)) => {
                    if bytes.len() > MAX_SERVER_MESSAGE_BYTES {
                        self.close_oversized_message(bytes.len(), &mut events);
                        break;
                    }
                    if let Ok(text) = std::str::from_utf8(&bytes) {
                        self.handle_text(text, &mut events);
                    }
                }
                Ok(Message::Ping(_)) => {
                    // tungstenite queues the pong automatically; flush it.
                    let _ = self.socket.flush();
                }
                Ok(Message::Pong(_) | Message::Frame(_)) => {}
                Ok(Message::Close(frame)) => {
                    self.closed = true;
                    self.promote_pending(&mut events);
                    events.push(VoiceEvent::Closed(frame.map(|frame| u16::from(frame.code))));
                    break;
                }
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    self.closed = true;
                    self.promote_pending(&mut events);
                    events.push(VoiceEvent::Closed(None));
                    break;
                }
                Err(error) => {
                    self.closed = true;
                    self.promote_pending(&mut events);
                    events.push(VoiceEvent::ReadError(error.to_string()));
                    events.push(VoiceEvent::Closed(None));
                    break;
                }
            }
            if self.closed {
                break;
            }
        }
        events
    }

    fn close_oversized_message(&mut self, length: usize, events: &mut Vec<VoiceEvent>) {
        self.closed = true;
        self.promote_pending(events);
        events.push(VoiceEvent::ReadError(format!(
            "voice server message is {length} bytes, exceeding the \
             {MAX_SERVER_MESSAGE_BYTES}-byte limit"
        )));
        events.push(VoiceEvent::Closed(Some(1009)));
    }

    fn handle_text(&mut self, text: &str, events: &mut Vec<VoiceEvent>) {
        let Some(message) = protocol::parse_server_message(text) else {
            return;
        };
        match message {
            ServerMessage::TranscriptText(data) => {
                if self.finalized {
                    self.saw_transcript_since_close = true;
                }
                for event in self.accumulator.push_text(&data) {
                    events.push(transcript_event(event));
                }
                self.note_transcript_truncation(events);
            }
            ServerMessage::TranscriptEndpoint => {
                if self.finalized {
                    self.saw_endpoint_since_close = true;
                }
                if let Some(event) = self.accumulator.endpoint() {
                    events.push(transcript_event(event));
                }
                self.note_transcript_truncation(events);
            }
            ServerMessage::TranscriptError(description) => {
                // Legacy suppresses errors once finalizing: `onError` would
                // wipe the accumulated transcript before the caller reads it.
                if !self.finalized {
                    events.push(VoiceEvent::TranscriptError(description));
                }
            }
            ServerMessage::Error(message) => {
                if !self.finalized {
                    events.push(VoiceEvent::ServerError(message));
                }
            }
        }
    }

    fn promote_pending(&mut self, events: &mut Vec<VoiceEvent>) {
        if let Some(event) = self.accumulator.promote_pending() {
            events.push(transcript_event(event));
        }
        self.note_transcript_truncation(events);
    }

    fn note_transcript_truncation(&mut self, events: &mut Vec<VoiceEvent>) {
        if self.accumulator.take_truncated() {
            events.push(VoiceEvent::TranscriptError(format!(
                "voice transcript exceeded the {MAX_TRANSCRIPT_BYTES}-byte limit; \
                 additional or partial text was truncated"
            )));
        }
    }
}

fn transcript_event(event: TranscriptEvent) -> VoiceEvent {
    match event {
        TranscriptEvent::Interim(text) => VoiceEvent::Interim(text),
        TranscriptEvent::Final(text) => VoiceEvent::Final(text),
    }
}

/// `connectVoiceStream`'s socket setup (`voiceStreamSTT.ts:132-190`).
pub fn connect(url: &str, token: &str) -> Result<VoiceStream, ConnectError> {
    connect_with_timeout(url, token, CONNECT_TIMEOUT)
}

/// [`connect`] with an explicit whole-handshake deadline. The deadline covers
/// DNS resolution, TCP connect, TLS, and the WebSocket upgrade; a local mock
/// server completes well inside it.
pub fn connect_with_timeout(
    url: &str,
    token: &str,
    timeout: Duration,
) -> Result<VoiceStream, ConnectError> {
    if timeout.is_zero() {
        return Err(ConnectError::Transport(
            "voice stream connect timeout must be greater than zero".to_owned(),
        ));
    }
    if token.len() > MAX_TOKEN_BYTES || token.bytes().any(|byte| byte <= 0x1f || byte == 0x7f) {
        return Err(ConnectError::Transport(
            "voice bearer token contains invalid header characters".to_owned(),
        ));
    }
    let uri: tungstenite::http::Uri = url.parse().map_err(|error| {
        ConnectError::Transport(format!("invalid voice stream URL {url}: {error}"))
    })?;
    if !matches!(uri.scheme_str(), Some("ws" | "wss")) || uri.host().is_none() {
        return Err(ConnectError::Transport(format!(
            "voice stream URL must be a ws(s) URL with a host: {url}"
        )));
    }
    let request = ClientRequestBuilder::new(uri)
        .with_header("Authorization", format!("Bearer {token}"))
        .with_header("x-app", "cli")
        .with_header("User-Agent", user_agent())
        .into_client_request()
        .map_err(|error| {
            ConnectError::Transport(format!("could not build voice stream request: {error}"))
        })?;

    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("voice-connect".into())
        .spawn(move || {
            let _ = sender.send(connect_with_request(request, timeout));
        })
        .map_err(|error| {
            ConnectError::Transport(format!("could not start voice stream connector: {error}"))
        })?;

    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(ConnectError::Transport(format!(
            "voice stream connection timed out after {}ms",
            timeout.as_millis()
        ))),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(ConnectError::Transport(
            "voice stream connector ended without a result".to_owned(),
        )),
    }
}

fn connect_with_request(
    request: tungstenite::handshake::client::Request,
    timeout: Duration,
) -> Result<VoiceStream, ConnectError> {
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or_else(|| ConnectError::Transport("voice stream URL has no host".to_owned()))?;
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss") => 443,
        _ => 80,
    });
    let cleanup_timeout = timeout.saturating_add(CONNECT_CLEANUP_GRACE);
    let stream = connect_tcp(host, port, timeout)?;
    stream
        .set_nodelay(true)
        .and_then(|()| stream.set_read_timeout(Some(cleanup_timeout)))
        .and_then(|()| stream.set_write_timeout(Some(cleanup_timeout)))
        .map_err(|error| {
            ConnectError::Transport(format!("could not configure voice stream socket: {error}"))
        })?;

    let (mut socket, _response) =
        tungstenite::client_tls(request, stream).map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => map_connect_error(error),
            tungstenite::HandshakeError::Interrupted(_) => ConnectError::Transport(
                "voice stream handshake was interrupted before the deadline".to_owned(),
            ),
        })?;
    set_read_timeout(&mut socket, Some(READ_TIMEOUT)).map_err(|error| {
        ConnectError::Transport(format!(
            "could not set the voice stream read timeout: {error}"
        ))
    })?;
    socket
        .send(Message::Text(KEEPALIVE_MSG.into()))
        .map_err(map_connect_error)?;
    set_write_timeout(&mut socket, None).map_err(|error| {
        ConnectError::Transport(format!(
            "could not reset the voice stream write timeout: {error}"
        ))
    })?;
    Ok(VoiceStream {
        socket,
        accumulator: TranscriptAccumulator::default(),
        events: Vec::new(),
        closed: false,
        finalized: false,
        saw_transcript_since_close: false,
        saw_endpoint_since_close: false,
        next_keepalive: Instant::now() + KEEPALIVE_INTERVAL,
        keepalive_interval: KEEPALIVE_INTERVAL,
    })
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, ConnectError> {
    let started = Instant::now();
    let addresses = (host, port).to_socket_addrs().map_err(|error| {
        ConnectError::Transport(format!(
            "could not resolve voice stream host {host}: {error}"
        ))
    })?;
    let mut last_error = None;
    for address in addresses {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(format!("{address}: {error}")),
        }
    }
    Err(ConnectError::Transport(format!(
        "could not connect to voice stream host {host}:{port} within {}ms{}",
        timeout.as_millis(),
        last_error.map_or_default(|error| format!(" ({error})"))
    )))
}

impl Drop for VoiceStream {
    fn drop(&mut self) {
        self.close();
    }
}

fn map_connect_error(error: tungstenite::Error) -> ConnectError {
    match error {
        tungstenite::Error::Http(response) => ConnectError::UpgradeRejected {
            status: response.status().as_u16(),
        },
        other => ConnectError::Transport(other.to_string()),
    }
}

fn set_read_timeout(socket: &mut WsSocket, timeout: Option<Duration>) -> io::Result<()> {
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream.set_read_timeout(timeout),
        // rustls' `StreamOwned` exposes its transport; this is the TLS path a
        // production `wss://` connection takes.
        MaybeTlsStream::Rustls(stream) => stream.sock.set_read_timeout(timeout),
        // `MaybeTlsStream` is `#[non_exhaustive]`; native-tls is not enabled by
        // this crate's feature set, so no other variant can be constructed.
        _ => Ok(()),
    }
}

fn set_write_timeout(socket: &mut WsSocket, timeout: Option<Duration>) -> io::Result<()> {
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => stream.set_write_timeout(timeout),
        MaybeTlsStream::Rustls(stream) => stream.sock.set_write_timeout(timeout),
        _ => Ok(()),
    }
}

fn user_agent() -> String {
    let user_type = std::env::var("USER_TYPE").ok();
    let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
    let mut suffix = String::new();
    if let Some(version) = std::env::var("CLAUDE_AGENT_SDK_VERSION")
        .ok()
        .filter(|value| !value.is_empty())
    {
        let _ = write!(suffix, ", agent-sdk/{version}");
    }
    if let Some(app) = std::env::var("CLAUDE_AGENT_SDK_CLIENT_APP")
        .ok()
        .filter(|value| !value.is_empty())
    {
        let _ = write!(suffix, ", client-app/{app}");
    }
    format!(
        "claude-cli/{} ({}, {}{suffix})",
        crate::bootstrap::legacy_version(),
        user_type.as_deref().unwrap_or("undefined"),
        entrypoint.as_deref().unwrap_or("cli"),
    )
}
