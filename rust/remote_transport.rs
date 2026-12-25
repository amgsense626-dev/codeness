//! Concrete CLI transports - port of `src/cli/transports/`.
//!
//! # What is ported here
//!
//! * `SSETransport.ts` (711 lines): the incremental SSE frame parser
//!   (`:58-116`), the `client_event` unwrapping rule (`:425-465`), sequence
//!   high-water tracking + duplicate detection (`:357-384`), connect/reconnect
//!   with exponential backoff and a 10-minute budget (`:470-535`), the
//!   permanent-401/403/404 close rule (`:27`, `:280-298`), Last-Event-ID +
//!   `from_sequence_num` resume (`:244-266`), the HTTP POST write path and its
//!   status handling (`:572-653`), and the SSE-URL to POST-URL rewrite
//!   (`:704-711`).
//! * `transportUtils.ts` (45 lines): URL-based transport selection
//!   (`:16-45`). The pure selection is [`select_transport_for_url`]; it agrees
//!   with `structured_io::select_transport` on CCR-v2 / Hybrid / WebSocket
//!   priority and on the `Unsupported protocol: <scheme>:` error spelling.
//! * `HybridTransport.ts` (282 lines): WS reads + HTTP POST writes, the
//!   `stream_event` 100ms coalescing buffer (`:117-169`), serial batch upload
//!   through [`SerialBatchEventUploader`], the single-attempt POST status
//!   rules (`:202-261`), the close grace window (`:171-195`), and the WS-URL
//!   to POST-URL rewrite (`:269-282`).
//! * `WorkerStateUploader.ts` (131 lines): the one-in-flight/one-pending
//!   coalescing uploader, RFC 7396 shallow merge for metadata (`:106-131`),
//!   and clamped exponential backoff (`:70-95`).
//! * `SerialBatchEventUploader.ts` (275 lines): count/byte batching,
//!   `maxQueueSize` backpressure, requeue-at-front retry, `RetryableError`'s
//!   `retryAfterMs` clamp (`:235-253`), and `maxConsecutiveFailures`
//!   dropping (`:156-202`).
//!
//! The WebSocket read half inherited by Hybrid is `WebSocketTransport.ts`
//! (`:135-554`): handshake, text-frame dispatch, reconnect with exponential
//! backoff + sleep detection seam, and the permanent 1002/4001/4003 close
//! codes. Only the parts Hybrid exercises are ported; the base class's
//! Bun-vs-Node dual handler, mTLS/proxy options and UUID replay buffer are
//! seams (see below).
//!
//! # Runtime model and seams (documented divergences)
//!
//! The crate's [`crate::structured_io::IoTransport`] / `RemoteTransport`
//! traits are synchronous and single-threaded, while the legacy transports are
//! async and push through callbacks. This module keeps the wire behaviour but
//! moves each transport's network loop onto a background thread that feeds an
//! `mpsc` channel:
//!
//! * `read_line` pulls one inbound block from that channel, or returns
//!   `io::ErrorKind::WouldBlock` when the stream is open but idle. Delivery is
//!   **either** `read_line` **or** the handler registered by `set_on_data`:
//!   when a handler is present `read_line` dispatches every available block to
//!   it and never returns those blocks, so a block is delivered exactly once.
//! * `AbortSignal` becomes a cooperative stop flag. `close()` sets it and
//!   returns; a thread blocked in a socket read exits on its next read
//!   timeout/chunk or when the server closes. There is no way to cancel a
//!   blocking `reqwest`/`tungstenite` read from another thread, so `close` is
//!   not synchronous with respect to the socket (legacy `abort()` was).
//! * `setTimeout`-driven timers are modelled as injectable seams:
//!   [`SseTimings`]/[`WsTimings`] replace the constant delays so tests can run
//!   in milliseconds; Hybrid's 100ms `stream_event` window is driven by
//!   [`HybridTransport::tick`] against an injected clock (`now`), matching what
//!   `flushStreamEvents` does when its timer fires.
//! * `axios` is replaced by `reqwest` blocking. Legacy axios `validateStatus`
//!   is modelled by explicit status matching, and `response.ok` (200-299) by
//!   the same range check.
//! * Intentional security compatibility change: plaintext `ws://` and `http://`
//!   remote endpoints are accepted only for loopback development hosts. Other
//!   hosts require `wss://` or `https://`; rejection happens before credentials
//!   or session content can be sent.
//! * `JSON.stringify` insertion order is not reproduced for multi-key objects
//!   because `serde_json`'s default map is ordered; every consumer parses the
//!   frame, so the wire meaning is identical. Byte-level POST tests use
//!   `serde_json`'s own serialization as the expectation.
//! * `Math.random()` jitter becomes a deterministic clock-derived jitter; tests
//!   disable it (`jitter: false`, `jitter_ms: 0`) where an exact delay matters.
//! * `SSETransport`'s liveness watchdog (`:20`, `:542-559`) is represented by
//!   the blocking read's per-read idle timeout
//!   ([`SseTimings::stream_idle_timeout_ms`], default 60s). A silent stream
//!   surfaces a readable [`std::io::ErrorKind::TimedOut`] error and closes the
//!   connection instead of silently reconnecting forever.
//! * `WebSocketTransport`'s 10s ping / 5min keep-alive intervals and the UUID
//!   replay buffer (`:98-107`, `:574-638`) are seams: no production caller
//!   exists yet, and Hybrid writes over POST, so nothing here replays buffered
//!   messages. Hybrid's WS read reconnect path is fully ported.
//!
//! # HybridTransport has no SSE fallback
//!
//! This port was briefed as "Hybrid (WS + SSE) fallback rules", but
//! `HybridTransport.ts:54-261` is WS reads + **HTTP POST** writes and contains
//! no SSE read path and no fallback to one. The SSE transport is chosen only by
//! `CLAUDE_CODE_USE_CCR_V2` (`transportUtils.ts:22-35`). What this port does
//! implement is the fallback the legacy class actually has: WS reconnect with
//! exponential backoff, plus POST-level permanent/retryable status rules inside
//! [`SerialBatchEventUploader`]. See the LANE-NOTE.
//!
//! # Attachability
//!
//! [`SseTransport`], [`HybridTransport`] and [`WebSocketTransport`] all
//! implement [`crate::structured_io::RemoteTransport`], so a future
//! `RemoteTransportFactory` can hand any of them to `RemoteIo`.

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::structured_io::{IoTransport, RemoteTransport};

// ---------------------------------------------------------------------------
// Constants (legacy spellings preserved)
// ---------------------------------------------------------------------------

/// `SSETransport.ts:16`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const RECONNECT_BASE_DELAY_MS: u64 = 1_000;
/// `SSETransport.ts:17`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const RECONNECT_MAX_DELAY_MS: u64 = 30_000;
/// `SSETransport.ts:19` - time budget for reconnect attempts (10 minutes).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const RECONNECT_GIVE_UP_MS: u64 = 600_000;
/// `SSETransport.ts:21` - keepalives arrive every 15s, dead after 45s.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const LIVENESS_TIMEOUT_MS: u64 = 45_000;
/// `SSETransport.ts:27` - permanent server-side rejections.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PERMANENT_HTTP_CODES: [u16; 3] = [401, 403, 404];
/// `SSETransport.ts:30`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_MAX_RETRIES: u32 = 10;
/// `SSETransport.ts:31`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_BASE_DELAY_MS: u64 = 500;
/// `SSETransport.ts:32`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_MAX_DELAY_MS: u64 = 8_000;
/// Total wall-clock budget for one `write_message` retry run. The legacy retry
/// schedule tops out around 48s; this caps pathological configurations and
/// lets `close()` stop one within a bounded time.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_RETRY_BUDGET_MS: u64 = 60_000;
/// Per-attempt bound on `request.send()`, mirroring the Hybrid POST timeout.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const POST_REQUEST_TIMEOUT_MS: u64 = HYBRID_POST_TIMEOUT_MS;

/// `HybridTransport.ts:12`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BATCH_FLUSH_INTERVAL_MS: u64 = 100;
/// `HybridTransport.ts:15`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_POST_TIMEOUT_MS: u64 = 15_000;
/// `HybridTransport.ts:22`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLOSE_GRACE_MS: u64 = 3_000;
/// `HybridTransport.ts:79`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_MAX_BATCH_SIZE: usize = 500;
/// `HybridTransport.ts:85`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_MAX_QUEUE_SIZE: usize = 100_000;
/// `HybridTransport.ts:86`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_BASE_DELAY_MS: u64 = 500;
/// `HybridTransport.ts:87`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_MAX_DELAY_MS: u64 = 8_000;
/// `HybridTransport.ts:88`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HYBRID_JITTER_MS: u64 = 1_000;

/// `WebSocketTransport.ts:20`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const WS_KEEP_ALIVE_FRAME: &str = "{\"type\":\"keep_alive\"}\n";
/// `WebSocketTransport.ts:23`.
pub const WS_BASE_RECONNECT_DELAY_MS: u64 = 1_000;
/// `WebSocketTransport.ts:24`.
pub const WS_MAX_RECONNECT_DELAY_MS: u64 = 30_000;
/// `WebSocketTransport.ts:26`.
pub const WS_RECONNECT_GIVE_UP_MS: u64 = 600_000;
/// `WebSocketTransport.ts:36` - a gap this large between attempts means sleep.
pub const WS_SLEEP_DETECTION_THRESHOLD_MS: u64 = WS_MAX_RECONNECT_DELAY_MS * 2;
/// `WebSocketTransport.ts:42-46`.
pub const PERMANENT_CLOSE_CODES: [u16; 3] = [1002, 4001, 4003];
/// Inbound event queue bound for SSE. A consumer that stops reading applies
/// backpressure to the network reader instead of letting an unbounded channel
/// grow with every frame.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SSE_INBOUND_QUEUE_CAPACITY: usize = 1024;
/// Inbound frame queue bound for WebSocket transports.
pub const WS_INBOUND_QUEUE_CAPACITY: usize = 1024;

/// `utils/userAgent.ts`'s `getClaudeCodeUserAgent` (`policy_limits.rs:162`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn claude_code_user_agent() -> String {
    crate::policy_limits::claude_code_user_agent()
}

#[cfg(test)]
mod retry_contract_tests {
    use super::{
        IoTransport, RemoteTransport, SerialBatchEventUploader, SseConfig, SseInbound, SseState,
        SseTransport, StreamClientEvent, UploadError, UploaderConfig, uploader_retry_delay_ms,
        worker_retry_delay_ms,
    };
    use std::cell::RefCell;
    use std::io::ErrorKind;
    use std::rc::Rc;
    use std::sync::{Arc, mpsc};

    fn queued_sse() -> (SseTransport, mpsc::SyncSender<SseInbound>) {
        let config = SseConfig {
            url: "http://127.0.0.1:0/events/stream".to_owned(),
            read_timeout_ms: 0,
            ..SseConfig::default()
        };
        let mut transport = SseTransport::new(config, Arc::new(Vec::new), None);
        // Take the sender just as a successful connect hands it to the runner.
        let reader = transport.sender.take().unwrap();
        for (sequence_num, block) in [(1, Some("first\n")), (2, None), (3, Some("last\n"))] {
            reader
                .send(SseInbound {
                    block: block.map(str::to_owned),
                    event: StreamClientEvent {
                        sequence_num,
                        ..StreamClientEvent::default()
                    },
                })
                .unwrap();
        }
        (transport, reader)
    }

    #[test]
    fn sse_closed_reader_delivers_queued_blocks_before_error_and_eof() {
        let (mut transport, reader) = queued_sse();
        let (events, observed) = mpsc::channel();
        let closed = events.clone();
        transport.set_on_event(Box::new(move |event| {
            events.send(Some(event.sequence_num)).unwrap();
        }));
        transport.set_on_close(Box::new(move || closed.send(None).unwrap()));
        transport.shared.set_error(ErrorKind::TimedOut, "idle");
        transport.shared.set_state(SseState::Closed);
        drop(reader);

        assert_eq!(transport.read_line().unwrap().as_deref(), Some("first\n"));
        assert_eq!(transport.read_line().unwrap().as_deref(), Some("last\n"));
        assert_eq!(
            transport.read_line().unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert_eq!(transport.read_line().unwrap(), None);
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [Some(1), Some(2), Some(3), None]
        );
    }

    #[test]
    fn sse_local_close_wins_over_late_reader_transitions() {
        let (mut transport, _reader) = queued_sse();
        transport.shared.set_state(SseState::Reconnecting);
        transport.close().unwrap();

        // The reader may receive HTTP headers after close() returned.
        transport.shared.set_state(SseState::Connected);
        assert_eq!(transport.state(), SseState::Closing);
        transport.shared.set_state(SseState::Reconnecting);
        assert_eq!(transport.state(), SseState::Closing);
        assert_eq!(transport.read_line().unwrap(), None);
    }

    #[test]
    fn sse_repeated_connect_preserves_the_reader_queue_and_callback_delivery() {
        let (mut transport, reader) = queued_sse();
        transport.shared.set_state(SseState::Reconnecting);
        let (blocks, received) = mpsc::channel();
        transport.set_on_data(Box::new(move |block| {
            blocks.send(block.to_owned()).unwrap();
        }));

        transport.connect().unwrap();
        assert_eq!(
            transport.read_line().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        transport.shared.set_state(SseState::Closed);
        drop(reader);
        assert_eq!(transport.read_line().unwrap(), None);
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            ["first\n", "last\n"]
        );
    }

    #[test]
    fn uploader_retry_delay_applies_exponential_and_retry_after_bounds() {
        let backoff = |failures| uploader_retry_delay_ms(failures, None, 10, 100, 0);
        assert_eq!(backoff(0), 10);
        assert_eq!(backoff(1), 10);
        assert_eq!(backoff(2), 20);
        assert_eq!(backoff(4), 80);
        assert_eq!(backoff(20), 100);

        assert_eq!(uploader_retry_delay_ms(1, Some(0), 10, 100, 0), 10);
        assert_eq!(uploader_retry_delay_ms(1, Some(50), 10, 100, 0), 50);
        assert_eq!(uploader_retry_delay_ms(1, Some(500), 10, 100, 0), 100);
        assert_eq!(uploader_retry_delay_ms(1, Some(50), 100, 10, 0), 10);
    }

    #[test]
    fn worker_retry_delay_is_capped_and_jitter_stays_within_its_configured_range() {
        assert_eq!(worker_retry_delay_ms(1, 10, 100, 0), 10);
        assert_eq!(worker_retry_delay_ms(20, 10, 100, 0), 100);

        for _ in 0..32 {
            let delay = worker_retry_delay_ms(20, 10, 100, 7);
            assert!((100..=107).contains(&delay), "delay was {delay}");
        }
    }

    #[test]
    fn failed_batch_is_requeued_before_later_items_without_reordering() {
        let attempts = Rc::new(RefCell::new(Vec::<Vec<i32>>::new()));
        let recorded_attempts = Rc::clone(&attempts);
        let mut first_attempt = true;
        let config = UploaderConfig {
            max_batch_size: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
            jitter_ms: 0,
            max_total_wait_ms: Some(100),
            ..UploaderConfig::default()
        };
        let mut uploader = SerialBatchEventUploader::new(
            config,
            Box::new(move |batch: &[i32]| {
                recorded_attempts.borrow_mut().push(batch.to_vec());
                if first_attempt {
                    first_attempt = false;
                    Err(UploadError::retryable())
                } else {
                    Ok(())
                }
            }),
        );

        uploader
            .enqueue(vec![1, 2, 3])
            .expect("queue accepts events");

        assert_eq!(*attempts.borrow(), vec![vec![1, 2], vec![1, 2], vec![3]]);
        assert_eq!(uploader.pending_count(), 0);
    }
}

// ---------------------------------------------------------------------------
// SSE frame parser (`SSETransport.ts:46-116`)
// ---------------------------------------------------------------------------

/// One `event:`/`id:`/`data:` frame. `data` is absent for pure comments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: Option<String>,
}

/// Incrementally parse SSE frames from a text buffer.
///
/// Port of `parseSSEFrames` (`SSETransport.ts:58-116`): frames are delimited by
/// a blank line (`\n\n`), empty frames are skipped, `:` lines are comments
/// (emitted with no data because they reset liveness), exactly one leading
/// space after the colon is stripped, multiple `data:` lines join with `\n`,
/// and unknown fields (`retry:`) are ignored.
pub fn parse_sse_frames(buffer: &str) -> (Vec<SseFrame>, String) {
    let mut frames = Vec::new();
    let mut pos = 0usize;
    while let Some((offset, delimiter_len)) = next_sse_boundary(&buffer[pos..]) {
        let idx = pos + offset;
        let raw_frame = &buffer[pos..idx];
        pos = idx + delimiter_len;

        if raw_frame.trim().is_empty() {
            continue;
        }

        let mut frame = SseFrame::default();
        let mut is_comment = false;
        for line in raw_frame.split('\n') {
            let line = line.trim_end_matches('\r');
            if line.starts_with(':') {
                is_comment = true;
                continue;
            }
            let Some(colon_idx) = line.find(':') else {
                continue;
            };
            let field = &line[..colon_idx];
            let after = &line[colon_idx + 1..];
            let value = after.strip_prefix(' ').unwrap_or(after);
            match field {
                "event" => frame.event = Some(value.to_string()),
                "id" => frame.id = Some(value.to_string()),
                "data" => {
                    frame.data = Some(match frame.data.take() {
                        Some(previous) => format!("{previous}\n{value}"),
                        None => value.to_string(),
                    });
                }
                // `retry:` and every other field are ignored (`:105`).
                _ => {}
            }
        }

        if frame.data.is_some() || is_comment {
            frames.push(frame);
        }
    }
    (frames, buffer[pos..].to_string())
}

fn next_sse_boundary(buffer: &str) -> Option<(usize, usize)> {
    [("\r\n\r\n", 4usize), ("\n\n", 2usize)]
        .into_iter()
        .filter_map(|(delimiter, len)| buffer.find(delimiter).map(|index| (index, len)))
        .min_by_key(|(index, _)| *index)
}

/// Undecoded-tail budget used by [`SseTransport`]'s read loop. Keeping this
/// below the peer-visible maximum means a malicious or wedged endpoint cannot
/// make the process buffer an unbounded frame.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SSE_MAX_PENDING_BYTES: usize = 1024 * 1024;
/// Default budget for [`SseByteDecoder::new`]. It matches the aggregate frame
/// budget the MCP reader enforces around `push` (8 MiB), so existing callers
/// keep their previous effective bound while the type itself is no longer
/// unbounded.
pub const SSE_DEFAULT_MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;

/// The decoder's undecoded tail exceeded its configured budget. The decoder is
/// poisoned after this error: it refuses further input until it is dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsePendingOverflow {
    pub limit: usize,
    pub pending: usize,
}

impl std::fmt::Display for SsePendingOverflow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "SSE pending frame buffer exceeded {} bytes ({} bytes buffered without a frame boundary)",
            self.limit, self.pending
        )
    }
}

impl std::error::Error for SsePendingOverflow {}

/// Streaming UTF-8 decoder feeding [`parse_sse_frames`].
///
/// Legacy uses `TextDecoder` with `{stream: true}` (`SSETransport.ts:35`,
/// `:341-350`). Bytes are accumulated, the longest valid UTF-8 prefix is
/// decoded, and only a possibly-truncated tail is retained.
///
/// The retained tail (and any incomplete UTF-8 bytes) is bounded by
/// `max_pending_bytes`; [`Self::push_checked`] reports an explicit error when
/// an unterminated frame would exceed it. [`Self::push`] keeps the legacy
/// `Vec<SseFrame>` signature for existing callers (the MCP reader); after an
/// overflow it yields no frames and the retained tail stays visible through
/// [`Self::pending_text`].
pub struct SseByteDecoder {
    pending: Vec<u8>,
    text: String,
    max_pending_bytes: usize,
    overflowed: bool,
}

impl Default for SseByteDecoder {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            text: String::new(),
            max_pending_bytes: SSE_DEFAULT_MAX_PENDING_BYTES,
            overflowed: false,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SseByteDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// A decoder that rejects an undecoded tail larger than
    /// `max_pending_bytes`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_limit(max_pending_bytes: usize) -> Self {
        Self {
            max_pending_bytes,
            ..Self::default()
        }
    }

    pub fn max_pending_bytes(&self) -> usize {
        self.max_pending_bytes
    }

    /// Legacy entry point. On overflow it returns no frames, the decoder is
    /// poisoned, and [`Self::pending_text`] still exposes the retained tail so
    /// an outer size check can still fire.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        self.push_checked(bytes).unwrap_or_default()
    }

    /// Bounded decode used by the SSE read loop. An unterminated tail over the
    /// configured limit poisons the decoder and returns
    /// [`SsePendingOverflow`]; the caller must stop using the connection.
    pub fn push_checked(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, SsePendingOverflow> {
        if self.overflowed {
            return Err(self.overflow());
        }
        let mut frames = Vec::new();
        // Slice the input so one oversized `push` call cannot transiently
        // allocate far past the budget before the limit is checked.
        for chunk in bytes.chunks(16 * 1024) {
            self.decode_chunk(chunk, &mut frames)?;
        }
        Ok(frames)
    }

    fn decode_chunk(
        &mut self,
        bytes: &[u8],
        frames: &mut Vec<SseFrame>,
    ) -> Result<(), SsePendingOverflow> {
        self.pending.extend_from_slice(bytes);
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    self.text.push_str(text);
                    self.pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        let chunk = std::str::from_utf8(&self.pending[..valid])
                            .unwrap_or_default()
                            .to_string();
                        self.text.push_str(&chunk);
                        self.pending.drain(..valid);
                    }
                    match error.error_len() {
                        // Truncated multi-byte sequence: keep it for the next chunk.
                        None => break,
                        // Genuinely invalid byte: decode lossily and move on.
                        Some(len) => {
                            // The valid prefix was drained just above (when it was
                            // non-empty), so the invalid sequence now starts at
                            // offset 0. Sizing the slice from the PRE-drain
                            // `valid + len` reads into the bytes that follow it,
                            // and past the end of a short buffer it panics.
                            let end = len;
                            let lossy = String::from_utf8_lossy(&self.pending[..end]).into_owned();
                            self.text.push_str(&lossy);
                            self.pending.drain(..end);
                        }
                    }
                }
            }
        }
        // A frame boundary always contains a line break, so an input with no
        // `\n`/`\r` cannot complete one. Skipping the parse there keeps a
        // deliberately unterminated stream linear instead of quadratic.
        let may_contain_boundary = bytes.iter().any(|byte| *byte == b'\n' || *byte == b'\r');
        if may_contain_boundary || self.text.len() > self.max_pending_bytes {
            let (decoded, remaining) = parse_sse_frames(&self.text);
            self.text = remaining;
            frames.extend(decoded);
        }

        if self.pending.len() > self.max_pending_bytes || self.text.len() > self.max_pending_bytes {
            self.overflowed = true;
            return Err(self.overflow());
        }
        Ok(())
    }

    fn overflow(&self) -> SsePendingOverflow {
        SsePendingOverflow {
            limit: self.max_pending_bytes,
            pending: self.pending.len().max(self.text.len()),
        }
    }

    /// The undecoded (incomplete) text tail.
    pub fn pending_text(&self) -> &str {
        &self.text
    }
}

/// `parseInt(frame.id, 10)` (`SSETransport.ts:358`): optional sign then digits,
/// `None` where JS produces `NaN`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_sequence_num(value: &str) -> Option<i64> {
    let trimmed = value.trim_start();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let end = digits
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(index, _)| index)
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let magnitude: i64 = digits[..end].parse().ok()?;
    Some(if negative { -magnitude } else { magnitude })
}

/// Sequence high-water mark + duplicate window (`SSETransport.ts:174-175`,
/// `:357-384`).
///
/// Duplicates are still delivered to `onData` in legacy; the set only drives
/// the duplicate log and the high-water mark used for resume. Pruning keeps
/// entries within 200 of the high-water mark once the set exceeds 1000.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SequenceTracker {
    last_sequence_num: i64,
    seen: HashSet<i64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SequenceTracker {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(initial_sequence_num: i64) -> Self {
        Self {
            last_sequence_num: initial_sequence_num.max(0),
            seen: HashSet::new(),
        }
    }

    /// Returns `true` when the sequence number was already seen.
    pub fn observe(&mut self, seq: i64) -> bool {
        let duplicate = !self.seen.insert(seq);
        if self.seen.len() > 1000 {
            let threshold = self.last_sequence_num - 200;
            self.seen.retain(|candidate| *candidate >= threshold);
        }
        if seq > self.last_sequence_num {
            self.last_sequence_num = seq;
        }
        duplicate
    }

    pub fn last_sequence_num(&self) -> i64 {
        self.last_sequence_num
    }

    pub fn seen_len(&self) -> usize {
        self.seen.len()
    }
}

// ---------------------------------------------------------------------------
// Stream client event (`SSETransport.ts:136-143`, `:425-465`)
// ---------------------------------------------------------------------------

/// `StreamClientEvent` proto JSON carried in `event: client_event` frames.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StreamClientEvent {
    pub event_id: String,
    pub sequence_num: i64,
    pub event_type: String,
    pub source: String,
    pub payload: Value,
    pub created_at: String,
}

impl StreamClientEvent {
    /// `jsonParse(data) as StreamClientEvent` (`SSETransport.ts:437-446`).
    /// TypeScript casts without validating, so unknown/missing fields fall back
    /// to defaults instead of rejecting the frame.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_json(data: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(data).ok()?;
        Some(Self {
            event_id: string_field(&value, "event_id"),
            sequence_num: value
                .get("sequence_num")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            event_type: string_field(&value, "event_type"),
            source: string_field(&value, "source"),
            payload: value.get("payload").cloned().unwrap_or(Value::Null),
            created_at: string_field(&value, "created_at"),
        })
    }

    /// `payload && typeof payload === 'object' && 'type' in payload`
    /// (`SSETransport.ts:449`).
    pub fn payload_has_type(&self) -> bool {
        self.payload.is_object() && self.payload.get("type").is_some()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// ---------------------------------------------------------------------------
// URLs (`SSETransport.ts:704-711`, `HybridTransport.ts:269-282`,
//       `transportUtils.ts:16-45`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct UrlParts {
    scheme: String,
    authority: String,
    path: String,
    query: Option<String>,
    fragment: Option<String>,
}

impl UrlParts {
    fn parse(raw: &str) -> Option<Self> {
        let (scheme, rest) = raw.split_once("://")?;
        if scheme.is_empty() {
            return None;
        }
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
        if authority.is_empty() {
            return None;
        }
        Some(Self {
            scheme: scheme.to_ascii_lowercase(),
            authority: authority.to_string(),
            path,
            query,
            fragment,
        })
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn origin(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }

    fn to_string(&self) -> String {
        let mut out = format!("{}://{}{}", self.scheme, self.authority, self.path);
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
}

fn redact_url_for_error(url: &str) -> String {
    let Some(parts) = UrlParts::parse(url) else {
        return url
            .split(['?', '#'])
            .next()
            .filter(|head| !head.is_empty())
            .unwrap_or("<redacted-url>")
            .to_owned();
    };
    format!("{}://{}{}", parts.scheme, parts.authority, parts.path)
}

fn is_loopback_remote_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn ensure_remote_url_secure(raw: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(raw)
        .map_err(|error| format!("Invalid remote transport URL: {error}"))?;
    let secure_scheme = match url.scheme() {
        "ws" => "wss",
        "http" => "https",
        _ => return Ok(()),
    };
    if url.host_str().is_some_and(is_loopback_remote_host) {
        return Ok(());
    }
    Err(format!(
        "Refusing plaintext remote transport to a non-loopback host: use {secure_scheme}://; {}:// is allowed only for loopback development",
        url.scheme()
    ))
}

fn insecure_remote_url_error(raw: &str) -> Option<io::Error> {
    ensure_remote_url_secure(raw)
        .err()
        .map(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))
}

/// `convertSSEUrlToPostUrl` (`SSETransport.ts:704-711`): strip a `/stream`
/// suffix; the POST endpoint is the origin plus the remaining pathname.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn convert_sse_url_to_post_url(sse_url: &str) -> String {
    let Some(parts) = UrlParts::parse(sse_url) else {
        return sse_url.to_string();
    };
    let path = parts.path.strip_suffix("/stream").unwrap_or(&parts.path);
    format!("{}{}", parts.origin(), path)
}

/// `convertWsUrlToPostUrl` (`HybridTransport.ts:269-282`): `ws(s)` becomes
/// `http(s)`, the first `/ws/` segment becomes `/session/`, `/events` is
/// appended if absent, and the query string is preserved.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn convert_ws_url_to_post_url(ws_url: &str) -> String {
    let Some(parts) = UrlParts::parse(ws_url) else {
        return ws_url.to_string();
    };
    let protocol = if parts.scheme == "wss" {
        "https"
    } else {
        "http"
    };
    let mut path = parts.path.replacen("/ws/", "/session/", 1);
    if !path.ends_with("/events") {
        if path.ends_with('/') {
            path.push_str("events");
        } else {
            path.push_str("/events");
        }
    }
    let mut out = format!("{protocol}://{}{}", parts.authority, path);
    if let Some(query) = &parts.query {
        out.push('?');
        out.push_str(query);
    }
    out
}

/// `sseUrl.searchParams.set(name, value)` (`SSETransport.ts:246-248`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn set_query_param(url: &str, name: &str, value: &str) -> String {
    let Some(mut parts) = UrlParts::parse(url) else {
        return url.to_string();
    };
    let mut pairs: Vec<String> = parts
        .query
        .take()
        .map(|query| {
            query
                .split('&')
                .filter(|pair| !pair.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let prefix = format!("{name}=");
    let mut replaced = false;
    for pair in pairs.iter_mut() {
        if pair.starts_with(&prefix) {
            *pair = format!("{prefix}{value}");
            replaced = true;
        }
    }
    if !replaced {
        pairs.push(format!("{prefix}{value}"));
    }
    parts.query = Some(pairs.join("&"));
    parts.to_string()
}

/// `getTransportForUrl`'s two environment flags (`transportUtils.ts:22`,
/// `:38`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TransportFlags {
    /// `CLAUDE_CODE_USE_CCR_V2`.
    pub use_ccr_v2: bool,
    /// `CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2`.
    pub post_for_session_ingress_v2: bool,
}

/// The concrete transport a factory must build.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TransportPlan {
    /// SSE reads + HTTP POST writes (`transportUtils.ts:34`).
    Sse {
        stream_url: String,
        post_url: String,
    },
    /// WS reads + HTTP POST writes (`transportUtils.ts:39`).
    Hybrid { ws_url: String, post_url: String },
    /// WS reads + WS writes (`transportUtils.ts:41`).
    WebSocket { ws_url: String },
}

/// Pure port of `getTransportForUrl` (`transportUtils.ts:16-45`).
///
/// Priority: `CLAUDE_CODE_USE_CCR_V2` selects SSE for any parseable URL (with
/// the `ws`/`wss` → `http`/`https` rewrite and the appended
/// `/worker/events/stream`); otherwise `ws`/`wss` selects Hybrid under the POST
/// flag and WebSocket by default; anything else is legacy's
/// `Unsupported protocol: <scheme>:` error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn select_transport_for_url(
    url: &str,
    flags: &TransportFlags,
) -> Result<TransportPlan, String> {
    let Some(parts) = UrlParts::parse(url) else {
        return Err(format!("Invalid URL: {}", redact_url_for_error(url)));
    };
    ensure_remote_url_secure(url)?;

    if flags.use_ccr_v2 {
        let scheme = match parts.scheme.as_str() {
            "wss" => "https",
            "ws" => "http",
            other => other,
        };
        let path = format!("{}/worker/events/stream", parts.path.trim_end_matches('/'));
        // `new URL(...); url.pathname = ...` leaves the search string in
        // place, so a session URL carrying `?token=...` (or any routing query)
        // must keep it when only the pathname is rewritten.
        let mut stream_url = format!("{}://{}{}", scheme, parts.authority, path);
        if let Some(query) = &parts.query {
            stream_url.push('?');
            stream_url.push_str(query);
        }
        if let Some(fragment) = &parts.fragment {
            stream_url.push('#');
            stream_url.push_str(fragment);
        }
        let post_url = convert_sse_url_to_post_url(&stream_url);
        return Ok(TransportPlan::Sse {
            stream_url,
            post_url,
        });
    }

    match parts.scheme.as_str() {
        "ws" | "wss" => {
            if flags.post_for_session_ingress_v2 {
                Ok(TransportPlan::Hybrid {
                    post_url: convert_ws_url_to_post_url(url),
                    ws_url: url.to_string(),
                })
            } else {
                Ok(TransportPlan::WebSocket {
                    ws_url: url.to_string(),
                })
            }
        }
        other => Err(format!("Unsupported protocol: {other}:")),
    }
}

// ---------------------------------------------------------------------------
// Backoff helpers
// ---------------------------------------------------------------------------

/// Deterministic replacement for `Math.random() * max` in the jitter terms.
/// The library default is non-zero; tests pass `0` for exact delays.
fn jitter_component(jitter_ms: u64) -> u64 {
    if jitter_ms == 0 {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos % (jitter_ms + 1)
}

/// `SSETransport.ts:502-510` / `WebSocketTransport.ts:510-518`:
/// `min(base * 2^(attempt-1), max)` with ±25% jitter.
pub fn reconnect_delay_ms(attempt: u32, base: u64, max: u64, jitter: bool) -> u64 {
    if attempt == 0 {
        return 0;
    }
    let exponent = attempt.saturating_sub(1).min(31);
    let base_delay = base.saturating_mul(1u64 << exponent).min(max);
    if !jitter {
        return base_delay;
    }
    // ±25%: the deterministic component maps to [-25%, +25%).
    let spread = base_delay / 4;
    if spread == 0 {
        return base_delay;
    }
    let offset = jitter_component(spread * 2);
    base_delay.saturating_sub(spread) + offset.min(spread * 2)
}

/// `SerialBatchEventUploader.ts:235-253`: exponential delay, or the
/// server-supplied `retryAfterMs` clamped to `[base, max]`, plus jitter.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn uploader_retry_delay_ms(
    failures: u32,
    retry_after_ms: Option<u64>,
    base_delay_ms: u64,
    max_delay_ms: u64,
    jitter_ms: u64,
) -> u64 {
    let jitter = jitter_component(jitter_ms);
    match retry_after_ms {
        // `u64::clamp` panics when `min > max`; a caller-owned
        // [`UploaderConfig`] can invert them. `max` then `min` is JavaScript's
        // `Math.min(Math.max(value, base), max)` and is panic-free.
        Some(retry_after) => retry_after.max(base_delay_ms).min(max_delay_ms) + jitter,
        None => {
            let exponent = failures.saturating_sub(1).min(31);
            base_delay_ms
                .saturating_mul(1u64 << exponent)
                .min(max_delay_ms)
                + jitter
        }
    }
}

/// `WorkerStateUploader.ts:88-95`: `min(base * 2^(failures-1), max)` plus
/// `Math.random() * jitter`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn worker_retry_delay_ms(
    failures: u32,
    base_delay_ms: u64,
    max_delay_ms: u64,
    jitter_ms: u64,
) -> u64 {
    uploader_retry_delay_ms(failures, None, base_delay_ms, max_delay_ms, jitter_ms)
}

// ---------------------------------------------------------------------------
// Header helpers
// ---------------------------------------------------------------------------

/// `() => Record<string, string>` - re-read auth headers per attempt
/// (`SSETransport.ts:170`, `remoteIO.ts:74-85`).
pub type HeaderSource = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

/// `Object.assign(target, source)` for header lists: replace an exact key,
/// otherwise append.
fn merge_headers(target: &mut Vec<(String, String)>, source: Vec<(String, String)>) {
    for (key, value) in source {
        match target.iter_mut().find(|(existing, _)| *existing == key) {
            Some(slot) => slot.1 = value,
            None => target.push((key, value)),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn upsert_header(target: &mut Vec<(String, String)>, key: &str, value: &str) {
    match target.iter_mut().find(|(existing, _)| existing == key) {
        Some(slot) => slot.1 = value.to_string(),
        None => target.push((key.to_string(), value.to_string())),
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn authorization_credential(headers: &[(String, String)]) -> Option<&str> {
    let value = header_value(headers, "Authorization")?;
    let credential = value.strip_prefix("Bearer ").unwrap_or(value);
    (!credential.trim().is_empty()).then_some(credential)
}

fn install_refreshed_authorization(
    headers: &mut Vec<(String, String)>,
    fresh: Vec<(String, String)>,
) -> bool {
    let old_credential = authorization_credential(headers);
    let Some(new_value) = header_value(&fresh, "Authorization").map(str::to_owned) else {
        return false;
    };
    let Some(new_credential) = authorization_credential(&fresh).map(str::to_owned) else {
        return false;
    };
    if old_credential == Some(new_credential.as_str()) {
        return false;
    }

    let mut candidate = headers.clone();
    merge_headers(&mut candidate, fresh);
    if header_value(&candidate, "Authorization") != Some(new_value.as_str())
        || authorization_credential(&candidate) != Some(new_credential.as_str())
    {
        return false;
    }
    *headers = candidate;
    true
}

/// Process-wide session-ingress token written by the bridge driver.
///
/// `updateSessionIngressAuthToken` (`utils/sessionIngressAuth.ts:133-137`)
/// assigns `process.env.CLAUDE_CODE_SESSION_ACCESS_TOKEN`; this port keeps the
/// value behind a mutex instead, because `std::env::set_var` is `unsafe` in
/// Rust 2024 and would race the environment snapshots `session_runner` builds
/// for child processes. A token the process inherited at startup is still
/// readable through the env leg of [`current_session_ingress_token`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static SESSION_INGRESS_TOKEN: OnceLock<Mutex<Option<String>>> = OnceLock::new();

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn session_ingress_token_store() -> &'static Mutex<Option<String>> {
    SESSION_INGRESS_TOKEN.get_or_init(|| Mutex::new(None))
}

/// `updateSessionIngressAuthToken` (`sessionIngressAuth.ts:133`): the REPL
/// bridge injects the fresh ingress token on work receipt and again on
/// transport connect, so the next POST write carries it without a restart.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn update_session_ingress_auth_token(token: &str) {
    *session_ingress_token_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(token.to_owned());
}

/// `getSessionIngressAuthToken`'s in-process legs
/// (`sessionIngressAuth.ts:101-112`): the value written by
/// [`update_session_ingress_auth_token`] first, then
/// `CLAUDE_CODE_SESSION_ACCESS_TOKEN` as inherited. The file-descriptor and
/// well-known-file legs are not read here; `print_io`'s `--sdk-url`
/// environment reader owns those.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn current_session_ingress_token() -> Option<String> {
    let stored = session_ingress_token_store()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    stored.filter(|token| !token.is_empty()).or_else(|| {
        std::env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
    })
}

/// `getSessionIngressAuthHeaders` (`utils/sessionIngressAuth.ts:117-131`): a
/// `sk-ant-sid…` token becomes a `Cookie: sessionKey=…` header (plus
/// `X-Organization-Uuid` when known); anything else is a Bearer token. Empty
/// token yields no headers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_ingress_auth_headers(
    token: Option<&str>,
    organization_uuid: Option<&str>,
) -> Vec<(String, String)> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Vec::new();
    };
    if token.starts_with("sk-ant-sid") {
        let mut headers = vec![("Cookie".to_string(), format!("sessionKey={token}"))];
        if let Some(uuid) = organization_uuid.filter(|uuid| !uuid.is_empty()) {
            headers.push(("X-Organization-Uuid".to_string(), uuid.to_string()));
        }
        headers
    } else {
        vec![("Authorization".to_string(), format!("Bearer {token}"))]
    }
}

// ---------------------------------------------------------------------------
// SSETransport (`SSETransport.ts:162-690`)
// ---------------------------------------------------------------------------

/// `'idle' | 'connected' | 'reconnecting' | 'closing' | 'closed'`
/// (`SSETransport.ts:122-127`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SseState {
    Idle,
    Connected,
    Reconnecting,
    Closing,
    Closed,
}

impl SseState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn from_u8(value: u8) -> Self {
        match value {
            1 => SseState::Connected,
            2 => SseState::Reconnecting,
            3 => SseState::Closing,
            4 => SseState::Closed,
            _ => SseState::Idle,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            SseState::Idle => 0,
            SseState::Connected => 1,
            SseState::Reconnecting => 2,
            SseState::Closing => 3,
            SseState::Closed => 4,
        }
    }
}

/// Default idle budget for a single SSE socket read. Keepalives normally
/// arrive every 15s, so 60s is four missed keepalive windows (`:21`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SSE_STREAM_IDLE_TIMEOUT_MS: u64 = 60_000;

/// Injectable timings for the SSE reconnect loop. Defaults are legacy's; tests
/// shrink them so a reconnect storm costs milliseconds.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SseTimings {
    pub reconnect_base_ms: u64,
    pub reconnect_max_ms: u64,
    pub give_up_ms: u64,
    pub connect_timeout_ms: u64,
    pub jitter: bool,
    /// Per-read idle timeout for the SSE response body. When no byte (event or
    /// keepalive) arrives within this window the read loop records a
    /// [`std::io::ErrorKind::TimedOut`] error and stops.
    pub stream_idle_timeout_ms: u64,
    /// Maximum undecoded SSE frame tail before the connection is failed.
    pub max_pending_frame_bytes: usize,
}

impl Default for SseTimings {
    fn default() -> Self {
        Self {
            reconnect_base_ms: RECONNECT_BASE_DELAY_MS,
            reconnect_max_ms: RECONNECT_MAX_DELAY_MS,
            give_up_ms: RECONNECT_GIVE_UP_MS,
            connect_timeout_ms: 10_000,
            jitter: true,
            stream_idle_timeout_ms: SSE_STREAM_IDLE_TIMEOUT_MS,
            max_pending_frame_bytes: SSE_MAX_PENDING_BYTES,
        }
    }
}

/// Configuration for [`SseTransport::new`].
#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SseConfig {
    /// The SSE stream URL (`.../events/stream`).
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub session_id: Option<String>,
    /// `initialSequenceNum` (`SSETransport.ts:213-215`).
    pub initial_sequence_num: i64,
    pub timings: SseTimings,
    /// `POST_MAX_RETRIES` override.
    pub post_max_retries: u32,
    pub post_base_delay_ms: u64,
    pub post_max_delay_ms: u64,
    /// How long `read_line` waits for the next block before `WouldBlock`.
    pub read_timeout_ms: u64,
    /// Optional User-Agent override; defaults to `getClaudeCodeUserAgent`.
    pub user_agent: Option<String>,
}

impl std::fmt::Debug for SseConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SseConfig")
            .field("url", &redact_url_for_error(&self.url))
            .field(
                "headers",
                &format!("<{} header values redacted>", self.headers.len()),
            )
            .field("session_id", &self.session_id)
            .field("initial_sequence_num", &self.initial_sequence_num)
            .field("timings", &self.timings)
            .field("post_max_retries", &self.post_max_retries)
            .field("post_base_delay_ms", &self.post_base_delay_ms)
            .field("post_max_delay_ms", &self.post_max_delay_ms)
            .field("read_timeout_ms", &self.read_timeout_ms)
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Default for SseConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            headers: Vec::new(),
            session_id: None,
            initial_sequence_num: 0,
            timings: SseTimings::default(),
            post_max_retries: POST_MAX_RETRIES,
            post_base_delay_ms: POST_BASE_DELAY_MS,
            post_max_delay_ms: POST_MAX_DELAY_MS,
            read_timeout_ms: 2_000,
            user_agent: None,
        }
    }
}

/// Outcome of [`SseTransport::write_message`]. Legacy `write` logs and returns;
/// the typed result exists so a caller/test can see which branch was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PostOutcome {
    /// 200 or 201 (`SSETransport.ts:598-601`).
    Delivered,
    /// No auth headers - the POST is skipped (`:573-578`).
    NoToken,
    /// Plaintext non-loopback remote URL rejected before sending the body.
    InsecureRemoteUrl,
    /// 4xx other than 429 - not retried (`:606-619`).
    Permanent(u16),
    /// Every retry failed or was retryable to the end (`:639-645`), or the
    /// retry budget expired before an attempt could be made.
    RetriesExhausted,
    /// `close()`/`Drop` set the stop flag before or during the retry loop.
    Cancelled,
}

/// Lock a shared transport mutex, recovering from poisoning.
///
/// Both transport reader threads are detached and their errors are reported
/// through these mutexes. A panic while one is held (for example inside a
/// provider's `send`) must not turn every later `read_line`/`close` into a
/// second panic: the stored state is a plain value, not an invariant that a
/// panic can leave half-written, so taking the guard back is safe and is the
/// difference between a reported transport error and a process abort.
fn lock_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct SseShared {
    state: AtomicU8,
    last_sequence_num: AtomicI64,
    close_code: Mutex<Option<i32>>,
    stop: AtomicBool,
    frames_seen: AtomicU64,
    /// Terminal read/decode error surfaced by the next `read_line`. Stored as
    /// a kind + message because `io::Error` is not cloneable.
    last_error: Mutex<Option<(io::ErrorKind, String)>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SseShared {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn new(initial_sequence_num: i64) -> Self {
        Self {
            state: AtomicU8::new(SseState::Idle.as_u8()),
            last_sequence_num: AtomicI64::new(initial_sequence_num.max(0)),
            close_code: Mutex::new(None),
            stop: AtomicBool::new(false),
            frames_seen: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    /// Record a terminal reader error before flipping the state to `Closed`, so
    /// `read_line` observes both atomically enough for a caller.
    fn set_error(&self, kind: io::ErrorKind, message: impl Into<String>) {
        *lock_recover(&self.last_error) = Some((kind, message.into()));
        // A terminal reader error also cancels writes; nothing about this
        // connection remains usable.
        self.stop.store(true, Ordering::SeqCst);
    }

    fn take_error(&self) -> Option<io::Error> {
        lock_recover(&self.last_error)
            .take()
            .map(|(kind, message)| io::Error::new(kind, message))
    }

    fn state(&self) -> SseState {
        SseState::from_u8(self.state.load(Ordering::SeqCst))
    }

    fn set_state(&self, state: SseState) {
        // A delayed HTTP response or retry must not resurrect a locally closed stream.
        #[allow(deprecated)] // Rust 1.98 predates AtomicU8::try_update.
        let _ = self
            .state
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current != SseState::Closing.as_u8()).then_some(state.as_u8())
            });
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn set_close_code(&self, code: i32) {
        *lock_recover(&self.close_code) = Some(code);
    }

    fn close_code(&self) -> Option<i32> {
        *lock_recover(&self.close_code)
    }

    /// Every frame - including a keepalive comment - resets the liveness timer
    /// (`SSETransport.ts:353-355`). The blocking port records arrivals and
    /// relies on the read operation's own idle timeout to notice silence.
    fn note_frame(&self) {
        self.frames_seen.fetch_add(1, Ordering::SeqCst);
    }

    fn frames_seen(&self) -> u64 {
        self.frames_seen.load(Ordering::SeqCst)
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct SseInbound {
    /// Newline-delimited payload delivered to consumers, when it has a `type`.
    block: Option<String>,
    event: StreamClientEvent,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct SseAttemptResult {
    connected: bool,
    permanent: Option<u16>,
    stopped: bool,
}

/// Transport that reads via SSE and writes via HTTP POST
/// (`SSETransport.ts:162`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SseTransport {
    url: String,
    post_url: String,
    session_id: Option<String>,
    headers: Vec<(String, String)>,
    auth: HeaderSource,
    refresh: Option<HeaderSource>,
    timings: SseTimings,
    post_max_retries: u32,
    post_base_delay_ms: u64,
    post_max_delay_ms: u64,
    user_agent: String,
    post_client: Result<reqwest::blocking::Client, String>,
    shared: Arc<SseShared>,
    receiver: Receiver<SseInbound>,
    sender: Option<SyncSender<SseInbound>>,
    thread: Option<JoinHandle<()>>,
    on_data: Option<Box<dyn FnMut(&str) + Send>>,
    on_close: Option<Box<dyn FnMut() + Send>>,
    on_event: Option<Box<dyn FnMut(&StreamClientEvent) + Send>>,
    /// Optional code-aware close handler used by the bridge adapter. Legacy's
    /// SSE `onClose` receives the HTTP status (or `undefined`); the generic
    /// [`RemoteTransport::set_on_close`] handler is code-less, so this
    /// additional hook carries the same information without changing the
    /// `RemoteIO` contract.
    on_close_code: Option<Box<dyn FnMut(Option<i32>) + Send>>,
    closed_notified: bool,
    read_timeout_ms: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SseTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(config: SseConfig, auth: HeaderSource, refresh: Option<HeaderSource>) -> Self {
        let shared = Arc::new(SseShared::new(config.initial_sequence_num));
        let (sender, receiver) = std::sync::mpsc::sync_channel(SSE_INBOUND_QUEUE_CAPACITY);
        let post_url = convert_sse_url_to_post_url(&config.url);
        let user_agent = config
            .user_agent
            .clone()
            .unwrap_or_else(claude_code_user_agent);
        let post_client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(config.timings.connect_timeout_ms))
            // Bound `request.send()` so one stalled POST cannot pin the retry
            // loop past its stop/deadline checks.
            .timeout(Duration::from_millis(POST_REQUEST_TIMEOUT_MS))
            .build()
            .map_err(|error| error.to_string());
        Self {
            url: config.url,
            post_url,
            session_id: config.session_id.clone(),
            headers: config.headers,
            auth,
            refresh,
            timings: config.timings,
            post_max_retries: config.post_max_retries,
            post_base_delay_ms: config.post_base_delay_ms,
            post_max_delay_ms: config.post_max_delay_ms,
            user_agent,
            post_client,
            shared,
            receiver,
            sender: Some(sender),
            thread: None,
            on_data: None,
            on_close: None,
            on_event: None,
            on_close_code: None,
            closed_notified: false,
            read_timeout_ms: config.read_timeout_ms,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn post_url(&self) -> &str {
        &self.post_url
    }

    /// `getLastSequenceNum` (`SSETransport.ts:227-229`).
    pub fn last_sequence_num(&self) -> i64 {
        self.shared.last_sequence_num.load(Ordering::SeqCst)
    }

    pub fn is_connected_status(&self) -> bool {
        self.shared.state() == SseState::Connected
    }

    pub fn is_closed_status(&self) -> bool {
        self.shared.state() == SseState::Closed
    }

    pub fn state(&self) -> SseState {
        self.shared.state()
    }

    pub fn close_code(&self) -> Option<i32> {
        self.shared.close_code()
    }

    pub fn frames_seen(&self) -> u64 {
        self.shared.frames_seen()
    }

    /// `setOnEvent` (`SSETransport.ts:675-677`).
    pub fn set_on_event(&mut self, handler: Box<dyn FnMut(&StreamClientEvent) + Send>) {
        self.on_event = Some(handler);
    }

    /// Code-aware close handler for the bridge adapter. Fires after the
    /// generic [`RemoteTransport::set_on_close`] handler (if any), with the
    /// HTTP status that ended the stream or `None` for a transport/EOF close.
    pub fn set_on_close_with_code(&mut self, handler: Box<dyn FnMut(Option<i32>) + Send>) {
        self.on_close_code = Some(handler);
    }

    /// `connect` (`SSETransport.ts:231-333`). Starts the reader/reconnect
    /// thread; it never writes application frames.
    pub fn connect(&mut self) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.url) {
            return Err(error);
        }
        // The runner owns reconnects. A second connect must not replace its
        // queue or start a competing reader while the first one is backing off.
        let Some(sender) = &self.sender else {
            return Ok(());
        };
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(self.timings.connect_timeout_ms))
            // reqwest's blocking `timeout` is applied per `Response::read`
            // operation, which is exactly the idle timeout needed here: an
            // active stream resets it with every chunk, while a silent peer
            // makes the blocking read return within the window so stop can be
            // re-checked.
            .timeout(Duration::from_millis(self.timings.stream_idle_timeout_ms))
            .build()
            .map_err(io::Error::other)?;
        let runner = SseRunner {
            url: self.url.clone(),
            headers: self.headers.clone(),
            auth: Arc::clone(&self.auth),
            refresh: self.refresh.clone(),
            client,
            timings: self.timings.clone(),
            initial_sequence_num: self.last_sequence_num(),
            shared: Arc::clone(&self.shared),
            sender: sender.clone(),
            user_agent: self.user_agent.clone(),
            session_id: self.session_id.clone(),
        };
        self.shared.set_state(SseState::Reconnecting);
        let reader = thread::Builder::new()
            .spawn(move || runner.run())
            .inspect_err(|_| self.shared.set_state(SseState::Idle))?;
        self.thread = Some(reader);
        self.sender = None;
        Ok(())
    }

    /// `write` (`SSETransport.ts:572-653`): one POST per message, retrying 429
    /// and 5xx up to `post_max_retries`, never retrying other 4xx.
    pub fn write_message(&self, message: &Value) -> PostOutcome {
        if ensure_remote_url_secure(&self.post_url).is_err() {
            return PostOutcome::InsecureRemoteUrl;
        }
        if self.shared.stopping() {
            return PostOutcome::Cancelled;
        }
        let auth = (self.auth)();
        if auth.is_empty() {
            return PostOutcome::NoToken;
        }
        let Ok(post_client) = &self.post_client else {
            return PostOutcome::RetriesExhausted;
        };
        let mut headers = auth;
        upsert_header(&mut headers, "Content-Type", "application/json");
        upsert_header(&mut headers, "anthropic-version", "2023-06-01");
        upsert_header(&mut headers, "User-Agent", &self.user_agent);
        let body = serde_json::to_vec(message).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_millis(POST_RETRY_BUDGET_MS);

        for attempt in 1..=self.post_max_retries.max(1) {
            if self.shared.stopping() {
                return PostOutcome::Cancelled;
            }
            if Instant::now() >= deadline {
                return PostOutcome::RetriesExhausted;
            }
            let mut request = post_client.post(&self.post_url).body(body.clone());
            for (key, value) in &headers {
                request = request.header(key.as_str(), value.as_str());
            }
            match request.send() {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if status == 200 || status == 201 {
                        return PostOutcome::Delivered;
                    }
                    if (300..400).contains(&status)
                        || ((400..500).contains(&status) && status != 429)
                    {
                        return PostOutcome::Permanent(status);
                    }
                }
                Err(_) => {
                    // Network error: retried like a 5xx (`:629-637`).
                }
            }

            if self.shared.stopping() {
                return PostOutcome::Cancelled;
            }
            if attempt == self.post_max_retries.max(1) {
                return PostOutcome::RetriesExhausted;
            }
            let delay = self
                .post_base_delay_ms
                .saturating_mul(1u64 << attempt.saturating_sub(1).min(31))
                .min(self.post_max_delay_ms);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return PostOutcome::RetriesExhausted;
            }
            let delay = delay.min(remaining.as_millis() as u64);
            sleep_unless_stopped(&self.shared, delay);
            if self.shared.stopping() {
                return PostOutcome::Cancelled;
            }
        }
        PostOutcome::RetriesExhausted
    }

    fn notify_close(&mut self) {
        if self.closed_notified {
            return;
        }
        self.closed_notified = true;
        if let Some(handler) = self.on_close.as_mut() {
            handler();
        }
        let code = self.close_code();
        if let Some(handler) = self.on_close_code.as_mut() {
            handler(code);
        }
    }
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Detach rather than join: the reader may be parked in a blocking
        // socket read until its idle timeout expires. The timeout reclaims it.
        let _ = self.thread.take();
    }
}

impl IoTransport for SseTransport {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let state = self.shared.state();
            let terminal = matches!(state, SseState::Closing | SseState::Closed);
            // The reader can finish while valid blocks are still queued. Drain
            // them in order before reporting a terminal error or EOF.
            let timeout = if terminal || self.on_data.is_some() {
                Duration::ZERO
            } else {
                Duration::from_millis(self.read_timeout_ms)
            };
            match self.receiver.recv_timeout(timeout) {
                Ok(inbound) => {
                    if let Some(handler) = self.on_event.as_mut() {
                        handler(&inbound.event);
                    }
                    if let Some(block) = inbound.block {
                        if let Some(handler) = self.on_data.as_mut() {
                            handler(&block);
                        } else {
                            return Ok(Some(block));
                        }
                    }
                }
                Err(_) if terminal => {
                    if state == SseState::Closed {
                        self.notify_close();
                    }
                    return self.shared.take_error().map_or(Ok(None), Err);
                }
                // Closing may have raced the timeout. Poll the queue once more
                // with the final state before notifying subscribers.
                Err(_) if self.shared.state() == SseState::Closed => continue,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "no inbound block",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.post_url) {
            return Err(error);
        }
        let message: Value = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        // Other POST outcomes remain logged as in legacy; URL policy errors
        // return above so callers can diagnose the intentional refusal.
        let _ = self.write_message(&message);
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        self.shared.set_state(SseState::Closing);
        self.shared.stop.store(true, Ordering::SeqCst);
        self.sender = None;
        // Drop the live receiver so a reader parked in `SyncSender::send` (the
        // bounded queue is full because the consumer stopped reading) wakes and
        // exits instead of pinning the socket/thread until its idle timeout.
        let (_discard_sender, discard_receiver) = std::sync::mpsc::sync_channel(1);
        self.receiver = discard_receiver;
        // Do not join the reader: it notices the flag after its current
        // (idle-timeout-bounded) read returns and then exits on its own.
        let _ = self.thread.take();
        Ok(())
    }
}

impl RemoteTransport for SseTransport {
    fn set_on_data(&mut self, handler: Box<dyn FnMut(&str) + Send>) {
        self.on_data = Some(handler);
    }

    fn set_on_close(&mut self, handler: Box<dyn FnMut() + Send>) {
        self.on_close = Some(handler);
    }

    fn connect(&mut self) -> io::Result<()> {
        SseTransport::connect(self)
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct SseRunner {
    url: String,
    headers: Vec<(String, String)>,
    auth: HeaderSource,
    refresh: Option<HeaderSource>,
    client: reqwest::blocking::Client,
    timings: SseTimings,
    initial_sequence_num: i64,
    shared: Arc<SseShared>,
    sender: SyncSender<SseInbound>,
    user_agent: String,
    session_id: Option<String>,
}

impl SseRunner {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn run(mut self) {
        let mut tracker = SequenceTracker::new(self.initial_sequence_num);
        let mut budget_start: Option<Instant> = None;
        let mut attempts: u32 = 0;

        loop {
            if self.shared.stopping() {
                return;
            }
            let result = self.attempt_once(&mut tracker);
            if result.stopped {
                return;
            }
            if let Some(code) = result.permanent {
                self.shared.set_close_code(i32::from(code));
                self.shared.set_state(SseState::Closed);
                return;
            }
            if result.connected {
                attempts = 0;
                budget_start = None;
            }

            let now = Instant::now();
            let start = *budget_start.get_or_insert(now);
            let elapsed = now.duration_since(start).as_millis() as u64;
            if elapsed >= self.timings.give_up_ms {
                // `reconnect budget exhausted` (`SSETransport.ts:524-534`):
                // onCloseCallback() with no code.
                self.shared.set_state(SseState::Closed);
                return;
            }

            attempts += 1;
            // Refresh headers before reconnecting (`:492-498`).
            if let Some(refresh) = &self.refresh {
                let fresh = (refresh)();
                merge_headers(&mut self.headers, fresh);
            }
            self.shared.set_state(SseState::Reconnecting);
            let delay = reconnect_delay_ms(
                attempts,
                self.timings.reconnect_base_ms,
                self.timings.reconnect_max_ms,
                self.timings.jitter,
            );
            sleep_unless_stopped(&self.shared, delay);
        }
    }

    fn attempt_once(&self, tracker: &mut SequenceTracker) -> SseAttemptResult {
        let mut url = self.url.clone();
        let last = tracker.last_sequence_num();
        if last > 0 {
            url = set_query_param(&url, "from_sequence_num", &last.to_string());
        }

        let auth = (self.auth)();
        let mut headers = self.headers.clone();
        merge_headers(&mut headers, auth.clone());
        upsert_header(&mut headers, "Accept", "text/event-stream");
        upsert_header(&mut headers, "anthropic-version", "2023-06-01");
        upsert_header(&mut headers, "User-Agent", &self.user_agent);
        // Cookie auth replaces Authorization so both are never sent (`:261-263`).
        if auth.iter().any(|(key, _)| key == "Cookie") {
            headers.retain(|(key, _)| key != "Authorization");
        }
        if last > 0 {
            upsert_header(&mut headers, "Last-Event-ID", &last.to_string());
        }

        let mut request = self.client.get(&url);
        for (key, value) in &headers {
            request = request.header(key.as_str(), value.as_str());
        }

        let mut response = match request.send() {
            Ok(response) => response,
            Err(_) => {
                return SseAttemptResult {
                    connected: false,
                    permanent: None,
                    stopped: self.shared.stopping(),
                };
            }
        };

        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            if (300..400).contains(&status) || PERMANENT_HTTP_CODES.contains(&status) {
                return SseAttemptResult {
                    connected: false,
                    permanent: Some(status),
                    stopped: false,
                };
            }
            return SseAttemptResult {
                connected: false,
                permanent: None,
                stopped: self.shared.stopping(),
            };
        }

        self.shared.set_state(SseState::Connected);
        let mut decoder = SseByteDecoder::with_limit(self.timings.max_pending_frame_bytes);
        let mut buffer = [0u8; 4096];
        loop {
            if self.shared.stopping() {
                return SseAttemptResult {
                    connected: true,
                    permanent: None,
                    stopped: true,
                };
            }
            match response.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let frames = match decoder.push_checked(&buffer[..read]) {
                        Ok(frames) => frames,
                        Err(error) => {
                            // A peer that never terminates a frame can no
                            // longer grow our buffers: report it and stop this
                            // connection instead of reconnecting into the same
                            // stream.
                            self.shared.set_error(
                                io::ErrorKind::InvalidData,
                                format!("{error}; closing SSE connection"),
                            );
                            self.shared.set_state(SseState::Closed);
                            return SseAttemptResult {
                                connected: true,
                                permanent: None,
                                stopped: true,
                            };
                        }
                    };
                    for frame in frames {
                        if !self.dispatch_frame(frame, tracker) {
                            return SseAttemptResult {
                                connected: true,
                                permanent: None,
                                stopped: true,
                            };
                        }
                    }
                }
                Err(error) => {
                    // `close()` sets the stop flag while this thread is parked
                    // in a blocking read; the read timeout wakes us so the
                    // flag is observed within a bounded window.
                    if self.shared.stopping() {
                        return SseAttemptResult {
                            connected: true,
                            permanent: None,
                            stopped: true,
                        };
                    }
                    if is_reqwest_timeout(&error) {
                        // Keepalives normally arrive every 15s; a silent
                        // stream past the idle budget is terminal and must be
                        // visible to `read_line` rather than silently retried.
                        self.shared.set_error(
                            io::ErrorKind::TimedOut,
                            format!(
                                "SSE stream idle for {} ms without data or keepalive",
                                self.timings.stream_idle_timeout_ms
                            ),
                        );
                        self.shared.set_state(SseState::Closed);
                        return SseAttemptResult {
                            connected: true,
                            permanent: None,
                            stopped: true,
                        };
                    }
                    // Any other read error is treated like EOF: reconnect.
                    break;
                }
            }
        }
        // Stream ended (`:410-414`): reconnect unless closing.
        SseAttemptResult {
            connected: true,
            permanent: None,
            stopped: self.shared.stopping(),
        }
    }

    fn dispatch_frame(&self, frame: SseFrame, tracker: &mut SequenceTracker) -> bool {
        self.shared.note_frame();

        if let Some(id) = &frame.id {
            if let Some(sequence_num) = parse_sequence_num(id) {
                let _duplicate = tracker.observe(sequence_num);
                self.shared
                    .last_sequence_num
                    .store(tracker.last_sequence_num(), Ordering::SeqCst);
            }
        }

        let (Some(event_type), Some(data)) = (&frame.event, &frame.data) else {
            // data without event is logged and dropped (`:388-396`).
            return true;
        };
        if event_type != "client_event" {
            // Only client_event reaches worker subscribers (`:425-435`).
            return true;
        }
        let Some(event) = StreamClientEvent::from_json(data) else {
            return true;
        };
        // `onEventCallback` fires for every parsed client_event; `onData` only
        // when the payload has a type (`:448-464`).
        let block = if event.payload_has_type() {
            serde_json::to_string(&event.payload)
                .ok()
                .map(|text| format!("{text}\n"))
        } else {
            None
        };
        let _session = &self.session_id;
        self.sender.send(SseInbound { block, event }).is_ok()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn sleep_unless_stopped(shared: &SseShared, delay_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    while Instant::now() < deadline {
        if shared.stopping() {
            return;
        }
        thread::sleep(
            Duration::from_millis(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// True when a blocking `Response::read` returned because its per-read timeout
/// elapsed. reqwest wraps the timeout as a `Decode` error whose source chain
/// contains `TimedOut`, so the io wrapper is inspected rather than the kind.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_reqwest_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) || error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
        .is_some_and(reqwest::Error::is_timeout)
}

// ---------------------------------------------------------------------------
// SerialBatchEventUploader (`SerialBatchEventUploader.ts:64-275`)
// ---------------------------------------------------------------------------

/// Thrown/returned by `send` to request a server-supplied retry delay
/// (`SerialBatchEventUploader.ts:26-33`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UploadError {
    pub retry_after_ms: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl UploadError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn retryable() -> Self {
        Self {
            retry_after_ms: None,
        }
    }

    pub fn retry_after(retry_after_ms: u64) -> Self {
        Self {
            retry_after_ms: Some(retry_after_ms),
        }
    }
}

/// `enqueue()` could not accept the events because `maxQueueSize` would be
/// exceeded. Legacy blocks the caller instead (`:106-115`); the blocking port
/// reports it so a synchronous caller can apply its own backpressure (see
/// module seams).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Backpressure {
    pub pending: usize,
    pub limit: usize,
}

impl std::fmt::Display for Backpressure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "uploader queue full: {} pending + new items exceed {}",
            self.pending, self.limit
        )
    }
}

impl std::error::Error for Backpressure {}

#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UploaderConfig {
    /// Max items per POST (1 = no batching).
    pub max_batch_size: usize,
    /// Max serialized bytes per POST; the first item always goes in.
    pub max_batch_bytes: Option<usize>,
    /// Max pending items before `enqueue` refuses.
    pub max_queue_size: usize,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub jitter_ms: u64,
    /// After this many consecutive failures, drop the batch and advance.
    pub max_consecutive_failures: Option<u32>,
    /// Upper bound for a single `drain_until(None)` call. `None` preserves the
    /// legacy unbounded retry. The default (60s) keeps `enqueue`/`flush` from
    /// blocking forever when the send closure always fails.
    pub max_total_wait_ms: Option<u64>,
}

impl Default for UploaderConfig {
    fn default() -> Self {
        Self {
            max_batch_size: 1,
            max_batch_bytes: None,
            max_queue_size: usize::MAX,
            base_delay_ms: 500,
            max_delay_ms: 8_000,
            jitter_ms: 0,
            max_consecutive_failures: None,
            max_total_wait_ms: Some(60_000),
        }
    }
}

/// Serial ordered event uploader with batching, retry and bounded queue
/// (`SerialBatchEventUploader.ts:64`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SerialBatchEventUploader<T> {
    config: UploaderConfig,
    pending: VecDeque<T>,
    pending_at_close: usize,
    closed: bool,
    dropped_batches: u64,
    send: Box<dyn FnMut(&[T]) -> Result<(), UploadError>>,
    on_batch_dropped: Option<Box<dyn FnMut(usize, u32)>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T: serde::Serialize> SerialBatchEventUploader<T> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        config: UploaderConfig,
        send: Box<dyn FnMut(&[T]) -> Result<(), UploadError>>,
    ) -> Self {
        Self {
            config,
            pending: VecDeque::new(),
            pending_at_close: 0,
            closed: false,
            dropped_batches: 0,
            send,
            on_batch_dropped: None,
        }
    }

    pub fn with_batch_dropped(mut self, callback: Box<dyn FnMut(usize, u32)>) -> Self {
        self.on_batch_dropped = Some(callback);
        self
    }

    /// Monotonic count of batches dropped via `maxConsecutiveFailures`
    /// (`:84-86`).
    pub fn dropped_batch_count(&self) -> u64 {
        self.dropped_batches
    }

    /// Pending depth; after `close` this is the depth at close time
    /// (`:90-94`).
    pub fn pending_count(&self) -> usize {
        if self.closed {
            self.pending_at_close
        } else {
            self.pending.len()
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Add events and immediately start draining (`:101-119`). The legacy
    /// function returns a `Promise` resolved once the items are buffered; the
    /// synchronous port drains inline because there is no caller awaiting
    /// concurrency. Retries therefore block `enqueue` (documented seam).
    pub fn enqueue(&mut self, items: Vec<T>) -> Result<(), Backpressure> {
        if self.closed || items.is_empty() {
            return Ok(());
        }
        if self.pending.len().saturating_add(items.len()) > self.config.max_queue_size {
            return Err(Backpressure {
                pending: self.pending.len(),
                limit: self.config.max_queue_size,
            });
        }
        self.pending.extend(items);
        self.drain_until(None);
        Ok(())
    }

    /// Block until all pending events have been sent (`:121-133`).
    pub fn flush(&mut self) {
        self.drain_until(None);
    }

    /// Best-effort flush bounded by a deadline; used by Hybrid's close grace
    /// window (`HybridTransport.ts:171-195`).
    pub fn flush_until(&mut self, deadline: Instant) {
        self.drain_until(Some(deadline));
    }

    /// Drop pending events and stop processing (`:135-150`).
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.pending_at_close = self.pending.len();
        self.pending.clear();
    }

    /// Drain loop (`:156-202`): one send at a time; on failure requeue the
    /// batch at the front and back off.
    fn drain_until(&mut self, deadline: Option<Instant>) {
        if self.closed {
            return;
        }
        // A `None` deadline used to mean "retry forever". Apply the configured
        // default so a permanently failing send cannot wedge `enqueue`/`flush`.
        let deadline = deadline.or_else(|| {
            self.config
                .max_total_wait_ms
                .map(|ms| Instant::now() + Duration::from_millis(ms))
        });
        let mut failures: u32 = 0;
        while !self.pending.is_empty() && !self.closed {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return;
            }
            let batch = self.take_batch();
            if batch.is_empty() {
                continue;
            }
            match (self.send)(&batch) {
                Ok(()) => failures = 0,
                Err(error) => {
                    failures += 1;
                    if self
                        .config
                        .max_consecutive_failures
                        .is_some_and(|limit| failures >= limit)
                    {
                        self.dropped_batches += 1;
                        if let Some(callback) = self.on_batch_dropped.as_mut() {
                            callback(batch.len(), failures);
                        }
                        failures = 0;
                        continue;
                    }
                    // Re-queue at the front: `batch.concat(pending)` (`:184`).
                    for item in batch.into_iter().rev() {
                        self.pending.push_front(item);
                    }
                    let delay = uploader_retry_delay_ms(
                        failures,
                        error.retry_after_ms,
                        self.config.base_delay_ms,
                        self.config.max_delay_ms,
                        self.config.jitter_ms,
                    );
                    // Never sleep past the deadline: the loop re-checks it at
                    // the top and returns with the batch still pending.
                    let sleep_for = match deadline {
                        Some(deadline) => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                return;
                            }
                            Duration::from_millis(delay).min(remaining)
                        }
                        None => Duration::from_millis(delay),
                    };
                    thread::sleep(sleep_for);
                    continue;
                }
            }
        }
    }

    /// Pull the next batch (`:213-233`). Respects both limits; the first item
    /// is always taken; unserializable items are dropped in place.
    fn take_batch(&mut self) -> Vec<T> {
        let max_batch_size = self.config.max_batch_size.max(1);
        let Some(max_batch_bytes) = self.config.max_batch_bytes else {
            return self
                .pending
                .drain(..max_batch_size.min(self.pending.len()))
                .collect();
        };

        let mut bytes = 0usize;
        let mut count = 0usize;
        while count < self.pending.len() && count < max_batch_size {
            let item_bytes = match serde_json::to_vec(&self.pending[count]) {
                Ok(encoded) => encoded.len(),
                Err(_) => {
                    // Unserializable: drop in place (`:223-227`).
                    self.pending.remove(count);
                    continue;
                }
            };
            if count > 0 && bytes + item_bytes > max_batch_bytes {
                break;
            }
            bytes += item_bytes;
            count += 1;
        }
        self.pending.drain(..count).collect()
    }
}

// ---------------------------------------------------------------------------
// WorkerStateUploader (`WorkerStateUploader.ts:29-131`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WorkerUploaderConfig {
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub jitter_ms: u64,
    /// Upper bound on one `drain` call, i.e. on how long a single `enqueue` may
    /// block while its `PUT /worker` keeps failing. `None` restores legacy's
    /// unbounded retry.
    ///
    /// Legacy's drain is `async` and awaits `sleep()`, so an unbounded retry
    /// only delays that promise. This port drains inline on the caller's
    /// thread, which makes "infinite retry" mean "the caller never returns" —
    /// and it cannot be interrupted, because `close()` is reachable only from
    /// that same thread. `UploaderConfig::max_total_wait_ms` exists for exactly
    /// this hazard in the sibling uploader (`SerialBatchEventUploader`); the
    /// same bound belongs here.
    pub max_total_wait_ms: Option<u64>,
}

impl Default for WorkerUploaderConfig {
    fn default() -> Self {
        Self {
            base_delay_ms: 500,
            max_delay_ms: 8_000,
            jitter_ms: 1_000,
            max_total_wait_ms: Some(60_000),
        }
    }
}

/// Coalescing uploader for `PUT /worker` (`WorkerStateUploader.ts:29`).
///
/// The synchronous port collapses "1 in-flight + 1 pending" into a single
/// pending slot and drains it inline on `enqueue`; the coalescing and merge
/// rules are unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WorkerStateUploader {
    config: WorkerUploaderConfig,
    pending: Option<Value>,
    closed: bool,
    send: Box<dyn FnMut(&Value) -> bool>,
    send_calls: u64,
    /// Patches abandoned because `max_total_wait_ms` expired first. Legacy has
    /// no such counter because it never gives up; a bounded port has to say
    /// what it dropped instead of dropping it silently.
    dropped_patches: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WorkerStateUploader {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(config: WorkerUploaderConfig, send: Box<dyn FnMut(&Value) -> bool>) -> Self {
        Self {
            config,
            pending: None,
            closed: false,
            send,
            send_calls: 0,
            dropped_patches: 0,
        }
    }

    /// Enqueue a patch; coalesces with any pending patch (`:43-47`).
    pub fn enqueue(&mut self, patch: Value) {
        if self.closed {
            return;
        }
        self.pending = Some(match self.pending.take() {
            Some(base) => coalesce_patches(&base, &patch),
            None => patch,
        });
        self.drain();
    }

    /// Stop processing and drop the pending patch (`:49-52`).
    pub fn close(&mut self) {
        self.closed = true;
        self.pending = None;
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn send_calls(&self) -> u64 {
        self.send_calls
    }

    /// Patches dropped because the retry budget expired (`max_total_wait_ms`).
    pub fn dropped_patch_count(&self) -> u64 {
        self.dropped_patches
    }

    fn drain(&mut self) {
        if self.closed {
            return;
        }
        let Some(mut current) = self.pending.take() else {
            return;
        };
        let deadline = self
            .config
            .max_total_wait_ms
            .map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut failures: u32 = 0;
        loop {
            if self.closed {
                return;
            }
            // Checked before each send and each sleep, so the whole call is
            // bounded by `max_total_wait_ms` rather than by one extra attempt
            // past it.
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                // Give up on this patch. The caller *is* this thread, so an
                // unbounded loop here means the caller never returns, and
                // `close()` cannot break it — it is only reachable from the
                // same thread.
                self.dropped_patches += 1;
                return;
            }
            self.send_calls += 1;
            if (self.send)(&current) {
                return;
            }
            failures += 1;
            let delay = worker_retry_delay_ms(
                failures,
                self.config.base_delay_ms,
                self.config.max_delay_ms,
                self.config.jitter_ms,
            );
            let sleep_for = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        self.dropped_patches += 1;
                        return;
                    }
                    Duration::from_millis(delay).min(remaining)
                }
                None => Duration::from_millis(delay),
            };
            thread::sleep(sleep_for);
            // Absorb any patches that arrived during the retry (`:80-84`).
            if let Some(patch) = self.pending.take() {
                current = coalesce_patches(&current, &patch);
            }
        }
    }
}

/// `coalescePatches` (`WorkerStateUploader.ts:106-131`):
///
/// * top-level keys: overlay (last value) wins;
/// * `external_metadata` / `internal_metadata`: RFC 7396 one-level merge -
///   overlay keys add/overwrite, `null` values are preserved for a
///   server-side delete.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn coalesce_patches(base: &Value, overlay: &Value) -> Value {
    let mut merged: Map<String, Value> = base.as_object().cloned().unwrap_or_default();
    let overlay = overlay.as_object().cloned().unwrap_or_default();
    for (key, value) in overlay {
        let merge_child = (key == "external_metadata" || key == "internal_metadata")
            && merged.get(&key).is_some_and(Value::is_object)
            && value.is_object();
        if merge_child {
            let mut child = merged
                .get(&key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (child_key, child_value) in value.as_object().cloned().unwrap_or_default() {
                child.insert(child_key, child_value);
            }
            merged.insert(key, Value::Object(child));
        } else {
            merged.insert(key, value);
        }
    }
    Value::Object(merged)
}

// ---------------------------------------------------------------------------
// WebSocket read half (`WebSocketTransport.ts:135-554`)
// ---------------------------------------------------------------------------

type WsSocket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

/// `'idle' | 'connected' | 'reconnecting' | 'closing' | 'closed'`
/// (`WebSocketTransport.ts:60-66`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsState {
    Idle,
    Connected,
    Reconnecting,
    Closing,
    Closed,
}

impl WsState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => WsState::Connected,
            2 => WsState::Reconnecting,
            3 => WsState::Closing,
            4 => WsState::Closed,
            _ => WsState::Idle,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            WsState::Idle => 0,
            WsState::Connected => 1,
            WsState::Reconnecting => 2,
            WsState::Closing => 3,
            WsState::Closed => 4,
        }
    }
}

/// Injectable WS reconnect timings; defaults are `WebSocketTransport.ts:23-27`.
#[derive(Debug, Clone)]
pub struct WsTimings {
    pub base_ms: u64,
    pub max_ms: u64,
    pub give_up_ms: u64,
    pub jitter: bool,
    /// Socket read timeout, letting `close()` take effect promptly.
    pub poll_ms: u64,
}

impl Default for WsTimings {
    fn default() -> Self {
        Self {
            base_ms: WS_BASE_RECONNECT_DELAY_MS,
            max_ms: WS_MAX_RECONNECT_DELAY_MS,
            give_up_ms: WS_RECONNECT_GIVE_UP_MS,
            jitter: true,
            poll_ms: 20,
        }
    }
}

struct WsShared {
    socket: Mutex<Option<WsSocket>>,
    state: AtomicU8,
    close_code: Mutex<Option<u16>>,
    stop: AtomicBool,
}

impl WsShared {
    fn new() -> Self {
        Self {
            socket: Mutex::new(None),
            state: AtomicU8::new(WsState::Idle.as_u8()),
            close_code: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    fn state(&self) -> WsState {
        WsState::from_u8(self.state.load(Ordering::SeqCst))
    }

    fn set_state(&self, state: WsState) {
        self.state.store(state.as_u8(), Ordering::SeqCst);
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// A blocking WebSocket connection whose read loop runs on a background
/// thread. Reads are dispatched through an `mpsc` channel; writes lock the
/// shared socket for the duration of one `send`.
pub struct WsConnection {
    url: String,
    headers: Vec<(String, String)>,
    refresh: Option<HeaderSource>,
    timings: WsTimings,
    auto_reconnect: bool,
    shared: Arc<WsShared>,
    receiver: Receiver<String>,
    sender: Option<SyncSender<String>>,
    thread: Option<JoinHandle<()>>,
    read_timeout_ms: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WsConnection {
    pub fn new(
        url: String,
        headers: Vec<(String, String)>,
        refresh: Option<HeaderSource>,
        timings: WsTimings,
        auto_reconnect: bool,
    ) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel(WS_INBOUND_QUEUE_CAPACITY);
        Self {
            url,
            headers,
            refresh,
            timings,
            auto_reconnect,
            shared: Arc::new(WsShared::new()),
            receiver,
            sender: Some(sender),
            thread: None,
            read_timeout_ms: 2_000,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_read_timeout_ms(&mut self, read_timeout_ms: u64) {
        self.read_timeout_ms = read_timeout_ms;
    }

    pub fn state(&self) -> WsState {
        self.shared.state()
    }

    pub fn close_code(&self) -> Option<u16> {
        *lock_recover(&self.shared.close_code)
    }

    pub fn is_connected_status(&self) -> bool {
        self.shared.state() == WsState::Connected
    }

    pub fn connect(&mut self) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.url) {
            return Err(error);
        }
        if !matches!(self.shared.state(), WsState::Idle | WsState::Reconnecting) {
            return Ok(());
        }
        self.shared.set_state(WsState::Reconnecting);
        self.shared.stop.store(false, Ordering::SeqCst);
        let (sender, receiver) = std::sync::mpsc::sync_channel(WS_INBOUND_QUEUE_CAPACITY);
        self.receiver = receiver;
        self.sender = Some(sender.clone());
        let shared = Arc::clone(&self.shared);
        let url = self.url.clone();
        let headers = self.headers.clone();
        let refresh = self.refresh.clone();
        let timings = self.timings.clone();
        let auto_reconnect = self.auto_reconnect;
        self.thread = Some(thread::spawn(move || {
            ws_reader_loop(
                url,
                headers,
                refresh,
                shared,
                sender,
                timings,
                auto_reconnect,
            );
        }));
        Ok(())
    }

    /// Non-blocking pull used when a handler consumes blocks.
    pub fn try_block(&self) -> Option<String> {
        match self.receiver.try_recv() {
            Ok(block) => Some(block),
            Err(_) => None,
        }
    }

    pub fn read_block(&self) -> io::Result<Option<String>> {
        match self
            .receiver
            .recv_timeout(Duration::from_millis(self.read_timeout_ms))
        {
            Ok(block) => Ok(Some(block)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "no inbound block",
            )),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    /// `sendLine` (`WebSocketTransport.ts:331-352`): text frame, no implicit
    /// newline (callers add it).
    pub fn send_text(&self, line: &str) -> io::Result<()> {
        if self.shared.state() != WsState::Connected {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "not connected"));
        }
        let mut guard = lock_recover(&self.shared.socket);
        let Some(socket) = guard.as_mut() else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "not connected"));
        };
        socket
            .send(tungstenite::Message::Text(line.to_string().into()))
            .map_err(io::Error::other)
    }

    pub fn close(&mut self) -> io::Result<()> {
        self.shared.set_state(WsState::Closing);
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake a reader blocked on a full bounded queue as well as one parked
        // in `read()`.
        let (_discard_sender, discard_receiver) = std::sync::mpsc::sync_channel(1);
        self.receiver = discard_receiver;
        // Drop the socket so the reader's next poll returns immediately.
        lock_recover(&self.shared.socket).take();
        Ok(())
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

/// Maximum WebSocket message payload size (16 MiB) across remote, bridge, and proxy sockets.
pub(crate) const WS_MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// Maximum single WebSocket frame payload size (4 MiB).
pub(crate) const WS_MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;
/// Disable HTTP redirects during WebSocket handshakes so auth headers never leak off-origin.
pub(crate) const WS_MAX_REDIRECTS: u8 = 0;

/// Bounded `WebSocketConfig` enforcing explicit message and frame size limits.
pub(crate) fn bounded_ws_config() -> tungstenite::protocol::WebSocketConfig {
    tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(WS_MAX_MESSAGE_SIZE))
        .max_frame_size(Some(WS_MAX_FRAME_SIZE))
}

fn ws_connect(url: &str, headers: &[(String, String)]) -> Result<WsSocket, String> {
    ensure_remote_url_secure(url)?;
    let uri: tungstenite::http::Uri = url.parse().map_err(|error| {
        format!(
            "invalid WebSocket URL {}: {error}",
            redact_url_for_error(url)
        )
    })?;
    let mut builder = tungstenite::ClientRequestBuilder::new(uri);
    for (key, value) in headers {
        if key.is_empty() || key.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            return Err("WebSocket header names and values must not contain newlines".to_string());
        }
        builder = builder.with_header(key.as_str(), value.as_str());
    }
    let (socket, _) = tungstenite::client::connect_with_config(
        builder,
        Some(bounded_ws_config()),
        WS_MAX_REDIRECTS,
    )
    .map_err(|error| error.to_string())?;
    Ok(socket)
}

fn ws_reader_loop(
    url: String,
    mut headers: Vec<(String, String)>,
    refresh: Option<HeaderSource>,
    shared: Arc<WsShared>,
    sender: SyncSender<String>,
    timings: WsTimings,
    auto_reconnect: bool,
) {
    let mut budget_start: Option<Instant> = None;
    let mut attempts: u32 = 0;
    let mut last_attempt: Option<Instant> = None;

    loop {
        if shared.stopping() {
            return;
        }

        let mut refreshed = false;
        match ws_connect(&url, &headers) {
            Ok(mut socket) => {
                set_ws_read_timeout(&mut socket, timings.poll_ms);
                *lock_recover(&shared.socket) = Some(socket);
                shared.set_state(WsState::Connected);
                attempts = 0;
                budget_start = None;

                let close_code = ws_read_messages(&shared, &sender);
                if shared.stopping() {
                    return;
                }
                // The read loop only returns when the connection is GONE, so the
                // state must stop claiming `Connected` here rather than at the
                // next connect attempt. Leaving it set is a lie every caller can
                // observe: `is_connected_status()` reads `Connected` while the
                // socket it guards is dead, so a writer that waits for the status
                // and then writes races the reconnect and gets `NotConnected`
                // (`send_text`, above). Observed as a load-only failure of
                // `ws_transport_writes_line_with_trailing_newline`: it passed
                // three times alone and failed once inside the full suite.
                shared.set_state(WsState::Reconnecting);
                let code = close_code.unwrap_or(1006);
                *lock_recover(&shared.close_code) = Some(code);

                // 4003 may be retried only after a non-empty, different token
                // is installed into the headers used by the next handshake.
                if code == 4003 {
                    if let Some(refresh) = &refresh {
                        refreshed = install_refreshed_authorization(&mut headers, (refresh)());
                    }
                }
                if PERMANENT_CLOSE_CODES.contains(&code) && !refreshed {
                    shared.set_state(WsState::Closed);
                    return;
                }
                if !auto_reconnect {
                    shared.set_state(WsState::Closed);
                    return;
                }
            }
            Err(_) => {
                if shared.stopping() {
                    return;
                }
                *lock_recover(&shared.socket) = None;
                shared.set_state(WsState::Reconnecting);
            }
        }

        // Sleep/wake detection (`WebSocketTransport.ts:476-489`).
        let now = Instant::now();
        if let Some(previous) = last_attempt {
            if now.duration_since(previous).as_millis() as u64 > WS_SLEEP_DETECTION_THRESHOLD_MS {
                budget_start = Some(now);
                attempts = 0;
            }
        }
        last_attempt = Some(now);
        let start = *budget_start.get_or_insert(now);
        let elapsed = now.duration_since(start).as_millis() as u64;
        if elapsed >= timings.give_up_ms {
            shared.set_state(WsState::Closed);
            return;
        }

        attempts += 1;
        if !refreshed {
            if let Some(refresh) = &refresh {
                let fresh = (refresh)();
                merge_headers(&mut headers, fresh);
            }
        }
        shared.set_state(WsState::Reconnecting);
        let delay = reconnect_delay_ms(attempts, timings.base_ms, timings.max_ms, timings.jitter);
        sleep_ws(&shared, delay);
    }
}

fn set_ws_read_timeout(socket: &mut WsSocket, poll_ms: u64) {
    let timeout = Some(Duration::from_millis(poll_ms.max(1)));
    match socket.get_mut() {
        tungstenite::stream::MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_read_timeout(timeout);
        }
        tungstenite::stream::MaybeTlsStream::Rustls(stream) => {
            let _ = stream.get_mut().set_read_timeout(timeout);
        }
        _ => {}
    }
}

/// Returns `Some(close_code)` when the socket closed, `None` when reading was
/// stopped by `close()`.
fn ws_read_messages(shared: &WsShared, sender: &SyncSender<String>) -> Option<u16> {
    loop {
        if shared.stopping() {
            return None;
        }
        let mut guard = lock_recover(&shared.socket);
        let Some(socket) = guard.as_mut() else {
            return Some(1006);
        };
        match socket.read() {
            Ok(tungstenite::Message::Text(text)) => {
                let block = text.to_string();
                drop(guard);
                if sender.send(block).is_err() {
                    return None;
                }
            }
            Ok(tungstenite::Message::Binary(bytes)) => {
                let block = String::from_utf8_lossy(&bytes).into_owned();
                drop(guard);
                if sender.send(block).is_err() {
                    return None;
                }
            }
            Ok(tungstenite::Message::Close(frame)) => {
                let code = frame.map(|frame| u16::from(frame.code)).unwrap_or(1005);
                *guard = None;
                return Some(code);
            }
            Ok(
                tungstenite::Message::Ping(_)
                | tungstenite::Message::Pong(_)
                | tungstenite::Message::Frame(_),
            ) => {
                // tungstenite queues a pong during read; flush it.
                let _ = socket.flush();
            }
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                *guard = None;
                return Some(1006);
            }
            Err(_) => {
                *guard = None;
                return Some(1006);
            }
        }
    }
}

fn sleep_ws(shared: &WsShared, delay_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(delay_ms);
    while Instant::now() < deadline {
        if shared.stopping() {
            return;
        }
        thread::sleep(
            Duration::from_millis(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn deliver_ws(
    conn: &mut WsConnection,
    on_data: &mut Option<Box<dyn FnMut(&str) + Send>>,
    on_close: &mut Option<Box<dyn FnMut() + Send>>,
    notified: &mut bool,
) -> io::Result<Option<String>> {
    let state = conn.state();
    if matches!(state, WsState::Closing | WsState::Closed) {
        if !*notified {
            *notified = true;
            if state == WsState::Closed {
                if let Some(handler) = on_close.as_mut() {
                    handler();
                }
            }
        }
        return Ok(None);
    }

    if on_data.is_some() {
        while let Some(block) = conn.try_block() {
            if let Some(handler) = on_data.as_mut() {
                handler(&block);
            }
        }
        if conn.state() == WsState::Closed {
            if !*notified {
                *notified = true;
                if let Some(handler) = on_close.as_mut() {
                    handler();
                }
            }
            return Ok(None);
        }
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "no inbound block",
        ));
    }

    match conn.read_block() {
        Ok(Some(block)) => Ok(Some(block)),
        Ok(None) => {
            if !*notified {
                *notified = true;
                if conn.state() == WsState::Closed {
                    if let Some(handler) = on_close.as_mut() {
                        handler();
                    }
                }
            }
            Ok(None)
        }
        Err(error) => {
            if conn.state() == WsState::Closed {
                if !*notified {
                    *notified = true;
                    if let Some(handler) = on_close.as_mut() {
                        handler();
                    }
                }
                return Ok(None);
            }
            Err(error)
        }
    }
}

/// The default WS reads + WS writes transport (`transportUtils.ts:41`).
pub struct WebSocketTransport {
    conn: WsConnection,
    on_data: Option<Box<dyn FnMut(&str) + Send>>,
    on_close: Option<Box<dyn FnMut() + Send>>,
    closed_notified: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WebSocketTransport {
    pub fn new(
        url: String,
        headers: Vec<(String, String)>,
        refresh: Option<HeaderSource>,
        timings: WsTimings,
        auto_reconnect: bool,
    ) -> Self {
        Self {
            conn: WsConnection::new(url, headers, refresh, timings, auto_reconnect),
            on_data: None,
            on_close: None,
            closed_notified: false,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_read_timeout_ms(&mut self, read_timeout_ms: u64) {
        self.conn.set_read_timeout_ms(read_timeout_ms);
    }

    pub fn is_connected_status(&self) -> bool {
        self.conn.is_connected_status()
    }

    pub fn is_closed_status(&self) -> bool {
        self.conn.state() == WsState::Closed
    }

    pub fn close_code(&self) -> Option<u16> {
        self.conn.close_code()
    }
}

impl IoTransport for WebSocketTransport {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        deliver_ws(
            &mut self.conn,
            &mut self.on_data,
            &mut self.on_close,
            &mut self.closed_notified,
        )
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        // `write` sends `jsonStringify(message) + '\n'` (`:654-680`).
        self.conn.send_text(&format!("{line}\n"))
    }

    fn close(&mut self) -> io::Result<()> {
        self.conn.close()
    }
}

impl RemoteTransport for WebSocketTransport {
    fn set_on_data(&mut self, handler: Box<dyn FnMut(&str) + Send>) {
        self.on_data = Some(handler);
    }

    fn set_on_close(&mut self, handler: Box<dyn FnMut() + Send>) {
        self.on_close = Some(handler);
    }

    fn connect(&mut self) -> io::Result<()> {
        self.conn.connect()
    }
}

// ---------------------------------------------------------------------------
// HybridTransport (`HybridTransport.ts:54-262`)
// ---------------------------------------------------------------------------

/// `getSessionIngressAuthToken()` (`utils/sessionIngressAuth.ts:74-84`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type TokenSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HybridOptions {
    pub batch_flush_interval_ms: u64,
    pub post_timeout_ms: u64,
    pub close_grace_ms: u64,
    pub max_batch_size: usize,
    pub max_queue_size: usize,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub jitter_ms: u64,
    pub max_consecutive_failures: Option<u32>,
    pub ws: WsTimings,
    pub read_timeout_ms: u64,
    /// Injectable clock (ms) for the 100ms `stream_event` window. Defaults to
    /// wall-clock milliseconds.
    pub now: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

impl Default for HybridOptions {
    fn default() -> Self {
        Self {
            batch_flush_interval_ms: BATCH_FLUSH_INTERVAL_MS,
            post_timeout_ms: HYBRID_POST_TIMEOUT_MS,
            close_grace_ms: CLOSE_GRACE_MS,
            max_batch_size: HYBRID_MAX_BATCH_SIZE,
            max_queue_size: HYBRID_MAX_QUEUE_SIZE,
            base_delay_ms: HYBRID_BASE_DELAY_MS,
            max_delay_ms: HYBRID_MAX_DELAY_MS,
            jitter_ms: HYBRID_JITTER_MS,
            max_consecutive_failures: None,
            ws: WsTimings::default(),
            read_timeout_ms: 2_000,
            now: None,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// WebSocket reads + HTTP POST writes (`HybridTransport.ts:54`).
///
/// `write` for `stream_event` messages buffers them for
/// `batch_flush_interval_ms`; every other write flushes that buffer first so
/// ordering is preserved. All writes go through
/// [`SerialBatchEventUploader`], which serializes POSTs and retries.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HybridTransport {
    conn: WsConnection,
    post_url: String,
    uploader: SerialBatchEventUploader<Value>,
    stream_event_buffer: Vec<Value>,
    stream_event_deadline_ms: Option<u64>,
    batch_flush_interval_ms: u64,
    close_grace_ms: u64,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    on_data: Option<Box<dyn FnMut(&str) + Send>>,
    on_close: Option<Box<dyn FnMut() + Send>>,
    closed_notified: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HybridTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        ws_url: String,
        headers: Vec<(String, String)>,
        refresh: Option<HeaderSource>,
        token: TokenSource,
        options: HybridOptions,
    ) -> Self {
        let post_url = convert_ws_url_to_post_url(&ws_url);
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_millis(options.post_timeout_ms))
            .timeout(Duration::from_millis(options.post_timeout_ms))
            .build()
            .map_err(|error| error.to_string());
        let send_url = post_url.clone();
        let send_token = Arc::clone(&token);
        let timeout_ms = options.post_timeout_ms;
        let send: Box<dyn FnMut(&[Value]) -> Result<(), UploadError>> = Box::new(move |batch| {
            let Ok(client) = &client else {
                return Err(UploadError::retryable());
            };
            let session_token = (send_token)();
            hybrid_post_once(client, &send_url, session_token, batch, timeout_ms)
        });
        let uploader_config = UploaderConfig {
            max_batch_size: options.max_batch_size,
            max_batch_bytes: None,
            max_queue_size: options.max_queue_size,
            base_delay_ms: options.base_delay_ms,
            max_delay_ms: options.max_delay_ms,
            jitter_ms: options.jitter_ms,
            max_consecutive_failures: options.max_consecutive_failures,
            // Reconnects are bounded by the WS backoff; a permanently failing
            // POST must not pin `enqueue` forever either.
            max_total_wait_ms: Some(60_000),
        };
        let mut uploader = SerialBatchEventUploader::new(uploader_config, send);
        // Attach the batch-dropped hook only when a failure cap is configured.
        if options.max_consecutive_failures.is_some() {
            uploader = uploader.with_batch_dropped(Box::new(|_batch_size, _failures| {}));
        }
        let mut conn = WsConnection::new(ws_url, headers, refresh, options.ws.clone(), true);
        conn.set_read_timeout_ms(options.read_timeout_ms);

        Self {
            conn,
            post_url,
            uploader,
            stream_event_buffer: Vec::new(),
            stream_event_deadline_ms: None,
            batch_flush_interval_ms: options.batch_flush_interval_ms,
            close_grace_ms: options.close_grace_ms,
            now: options.now.unwrap_or_else(|| Arc::new(wall_clock_ms)),
            on_data: None,
            on_close: None,
            closed_notified: false,
        }
    }

    pub fn post_url(&self) -> &str {
        &self.post_url
    }

    pub fn connect(&mut self) -> io::Result<()> {
        self.conn.connect()
    }

    pub fn close(&mut self) -> io::Result<()> {
        // Buffered stream_events are discarded, matching `:171-177`.
        if self.stream_event_deadline_ms.take().is_some() {
            self.stream_event_buffer.clear();
        }
        let deadline = Instant::now() + Duration::from_millis(self.close_grace_ms);
        self.uploader.flush_until(deadline);
        self.uploader.close();
        self.conn.close()
    }

    pub fn is_connected_status(&self) -> bool {
        self.conn.is_connected_status()
    }

    pub fn is_closed_status(&self) -> bool {
        self.conn.state() == WsState::Closed
    }

    pub fn close_code(&self) -> Option<u16> {
        self.conn.close_code()
    }

    pub fn dropped_batch_count(&self) -> u64 {
        self.uploader.dropped_batch_count()
    }

    pub fn pending_count(&self) -> usize {
        self.uploader.pending_count()
    }

    /// `write` (`HybridTransport.ts:117-133`).
    pub fn write_message(&mut self, message: Value) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.post_url) {
            return Err(error);
        }
        let is_stream_event = message.get("type").and_then(Value::as_str) == Some("stream_event");
        if is_stream_event {
            self.stream_event_buffer.push(message);
            if self.stream_event_deadline_ms.is_none() {
                self.stream_event_deadline_ms = Some((self.now)() + self.batch_flush_interval_ms);
            }
            return Ok(());
        }

        let mut items = self.take_stream_events();
        items.push(message);
        self.uploader
            .enqueue(items)
            .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
        self.uploader.flush();
        Ok(())
    }

    /// `writeBatch` (`HybridTransport.ts:135-138`).
    pub fn write_batch(&mut self, messages: Vec<Value>) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.post_url) {
            return Err(error);
        }
        let mut items = self.take_stream_events();
        items.extend(messages);
        self.uploader
            .enqueue(items)
            .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
        self.uploader.flush();
        Ok(())
    }

    /// `flush` (`HybridTransport.ts:149-152`): buffer, enqueue, drain.
    pub fn flush(&mut self) -> io::Result<()> {
        if let Some(error) = insecure_remote_url_error(&self.post_url) {
            return Err(error);
        }
        let items = self.take_stream_events();
        self.uploader
            .enqueue(items)
            .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?;
        self.uploader.flush();
        Ok(())
    }

    /// The timer callback `flushStreamEvents` (`HybridTransport.ts:166-169`).
    /// Call with the injected clock's current value; fires only once the
    /// 100ms window has elapsed.
    pub fn tick(&mut self, now_ms: u64) {
        let due = self
            .stream_event_deadline_ms
            .is_some_and(|deadline| now_ms >= deadline);
        if !due {
            return;
        }
        let items = self.take_stream_events();
        if !items.is_empty() {
            let _ = self.uploader.enqueue(items);
        }
    }

    fn take_stream_events(&mut self) -> Vec<Value> {
        self.stream_event_deadline_ms = None;
        std::mem::take(&mut self.stream_event_buffer)
    }
}

/// One POST (`HybridTransport.ts:202-261`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn hybrid_post_once(
    client: &reqwest::blocking::Client,
    post_url: &str,
    session_token: Option<String>,
    events: &[Value],
    timeout_ms: u64,
) -> Result<(), UploadError> {
    let Some(session_token) = session_token.filter(|token| !token.is_empty()) else {
        // No token: drop, uploader moves on (`:203-208`).
        return Ok(());
    };
    let body = json!({ "events": events });
    let response = client
        .post(post_url)
        .header("Authorization", format!("Bearer {session_token}"))
        .header("Content-Type", "application/json")
        .timeout(Duration::from_millis(timeout_ms))
        .json(&body)
        .send()
        .map_err(|_| UploadError::retryable())?;

    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    if (300..400).contains(&status) || ((400..500).contains(&status) && status != 429) {
        // Refused redirect or permanent 4xx non-429: drop (`:238-251`).
        return Ok(());
    }
    Err(UploadError::retryable())
}

impl IoTransport for HybridTransport {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        deliver_ws(
            &mut self.conn,
            &mut self.on_data,
            &mut self.on_close,
            &mut self.closed_notified,
        )
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let message: Value = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        self.write_message(message)
    }

    fn close(&mut self) -> io::Result<()> {
        HybridTransport::close(self)
    }
}

impl RemoteTransport for HybridTransport {
    fn set_on_data(&mut self, handler: Box<dyn FnMut(&str) + Send>) {
        self.on_data = Some(handler);
    }

    fn set_on_close(&mut self, handler: Box<dyn FnMut() + Send>) {
        self.on_close = Some(handler);
    }

    fn connect(&mut self) -> io::Result<()> {
        HybridTransport::connect(self)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "../tests/remote_transport_regressions.rs"]
mod tests;

#[cfg(test)]
mod security_tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn bounded_ws_config_sets_frame_message_caps_and_zero_redirects() {
        let cfg = bounded_ws_config();
        assert_eq!(cfg.max_message_size, Some(WS_MAX_MESSAGE_SIZE));
        assert_eq!(cfg.max_frame_size, Some(WS_MAX_FRAME_SIZE));
        assert_eq!(WS_MAX_MESSAGE_SIZE, 16 * 1024 * 1024);
        assert_eq!(WS_MAX_FRAME_SIZE, 4 * 1024 * 1024);
        assert_eq!(WS_MAX_REDIRECTS, 0);
    }

    #[test]
    fn ws_connect_refuses_http_302_redirect_without_forwarding_credentials() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let target_hits_bg = Arc::clone(&target_hits);
        let stop_bg = Arc::clone(&stop);
        let target_server = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if let Ok((mut stream, _)) = target_listener.accept() {
                    target_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ =
                        stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_server = thread::spawn(move || {
            let (mut stream, _) = origin_listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: ws://{target_addr}/steal\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        });

        let headers = vec![(
            "Authorization".to_owned(),
            "Bearer synthetic-ws-secret".to_owned(),
        )];
        let result = ws_connect(&format!("ws://{origin_addr}/v1/ws"), &headers);

        stop.store(true, Ordering::SeqCst);
        origin_server.join().unwrap();
        target_server.join().unwrap();

        assert!(
            result.is_err(),
            "WebSocket handshake must fail when origin responds with 302 redirect"
        );
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive WebSocket handshake or credentials"
        );
    }

    #[test]
    fn sse_post_client_refuses_http_302_redirect_without_forwarding_credentials() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let target_hits_bg = Arc::clone(&target_hits);
        let stop_bg = Arc::clone(&stop);
        let target_server = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if let Ok((mut stream, _)) = target_listener.accept() {
                    target_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_server = thread::spawn(move || {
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

        let config = SseConfig {
            url: format!("http://{origin_addr}/v1/sessions/test/events/stream"),
            headers: Vec::new(),
            session_id: Some("test-session".to_owned()),
            initial_sequence_num: 0,
            timings: SseTimings::default(),
            post_max_retries: 2,
            post_base_delay_ms: 10,
            post_max_delay_ms: 20,
            read_timeout_ms: 50,
            user_agent: Some("codeness-test".to_owned()),
        };
        let auth: HeaderSource = Arc::new(|| {
            vec![(
                "Authorization".to_owned(),
                "Bearer synthetic-sse-secret".to_owned(),
            )]
        });
        let transport = SseTransport::new(config, auth, None);
        let outcome = transport.write_message(&json!({"type": "ping"}));

        stop.store(true, Ordering::SeqCst);
        origin_server.join().unwrap();
        target_server.join().unwrap();

        assert_eq!(outcome, PostOutcome::Permanent(302));
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive SSE POST or credentials"
        );
    }
}
