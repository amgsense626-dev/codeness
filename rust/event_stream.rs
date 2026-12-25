//! AWS `application/vnd.amazon.eventstream` framing — the transport Bedrock
//! actually puts on the wire for a streaming `Converse`/`InvokeModelWithResponse
//! Stream` call.
//!
//! This is **not** a port of legacy code. Legacy reaches Bedrock through the
//! `@anthropic-ai/bedrock-sdk` client (`src/services/api/client.ts:170-206`),
//! which depends on `@aws-sdk/client-bedrock-runtime` (`package.json:64`), and
//! the Smithy event-stream decoder inside that SDK. There is no frame parser
//! anywhere in `src/services/api/` — a repo-wide search for `event-stream`
//! framing hits only `text/event-stream` (`src/cli/transports/SSETransport.ts:257`,
//! `src/services/mcp/client.ts:467`, `src/services/api/dumpPrompts.ts:180`),
//! which is a different thing entirely. So the spec here is the wire format the
//! SDK implements, restated from its published structure, and the tests are
//! byte-level round-trips against hand-encoded frames rather than against a
//! legacy run: there is nothing to run legacy against, because legacy has no
//! Rust-visible equivalent of this layer.
//!
//! Frame layout (big-endian throughout):
//!
//! ```text
//! [0..4]   total byte length of this frame, including this field
//! [4..8]   headers-bytes length, excluding the 12-byte preamble
//! [8..12]  prelude CRC32 over bytes [0..8] — the two lengths only, never itself
//! [12..]   headers: for each header, name-length u8, name, type u8, value
//! [..]     payload bytes
//! [len-4:] message CRC32 over every preceding byte of the frame
//! ```
//!
//! The checksum is **CRC-32 (IEEE 802.3, reflected polynomial `0xEDB88320`)**,
//! not CRC-32C: `@smithy/eventstream-codec`'s `splitMessage` checksums through
//! `@aws-crypto/crc32`, whose lookup table is the IEEE one
//! (`node_modules/@aws-crypto/crc32/build/main/index.js:39-40`).
//!
//! Header `:message-type` is what the AWS deserializer dispatches on first
//! (`@smithy/eventstream-serde-universal`'s `getUnmarshalledStream.js:17-45`):
//! `event` → the `:event-type` member, `exception` → the `:exception-type`
//! member, `error` → an unmodeled error carrying `:error-code`. For
//! `InvokeModelWithResponseStream` the happy-path member is **`chunk`**
//! (`PayloadPart`), not `response`.
//!
//! Header type codes: 0/1 are booleans, 2–5 are signed integers of increasing
//! width, 6/7 are length-prefixed bytes/text, 8 is a millisecond timestamp,
//! and 9 is a 16-byte UUID.
//!
//! Only the pieces the transport needs are typed: `:event-type`, `:content-type`,
//! `exception` and the payload. Everything else is preserved verbatim so a future
//! caller can correlate it, because dropping an unknown header is how a decoder
//! silently lies about what the server sent.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The content type Bedrock uses for its event-stream responses. Checked by the
/// transport before it hands bytes to [`EventStreamDecoder`], because AWS also
/// answers a non-streaming request with plain JSON on the same endpoint.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const EVENT_STREAM_CONTENT_TYPE: &str = "application/vnd.amazon.eventstream";

/// Smithy event-stream header type codes.
mod header_type {
    pub const BOOL_TRUE: u8 = 0;
    pub const BOOL_FALSE: u8 = 1;
    pub const BYTE: u8 = 2;
    pub const SHORT: u8 = 3;
    pub const INT: u8 = 4;
    pub const LONG: u8 = 5;
    pub const BYTE_BUF: u8 = 6;
    pub const STRING: u8 = 7;
    pub const TIMESTAMP: u8 = 8;
    pub const UUID: u8 = 9;
}

/// One decoded frame header.
#[derive(Clone, Debug, PartialEq)]
pub enum EventHeader {
    Bool(bool),
    Int(i32),
    Long(i64),
    Bytes(Vec<u8>),
    /// UTF-8 where the sender meant text; raw lossy text otherwise.
    String(String),
    /// Milliseconds since the unix epoch.
    Timestamp(i64),
    Uuid([u8; 16]),
}

/// One complete event-stream frame.
#[derive(Clone, Debug, PartialEq)]
pub struct EventStreamFrame {
    /// The decoded `:event-type`. For `InvokeModelWithResponseStream` the
    /// happy-path value is **`chunk`** (`PayloadPart` in
    /// `@aws-sdk/client-bedrock-runtime`'s `ResponseStream` union); older
    /// encodings spell the same member `response`, so both are accepted
    /// downstream.
    pub event_type: Option<String>,
    /// The decoded `:message-type`: `event`, `exception` or `error`. This is the
    /// SDK's first-level discriminant (`getUnmarshalledStream.js:17`), and it is
    /// what distinguishes a modeled exception from model output when
    /// `:event-type` happens to be present too.
    pub message_type: Option<String>,
    pub content_type: Option<String>,
    /// True when this frame is an error, not model output: `:message-type:
    /// exception`, an `:exception-type` header, or the legacy `exception: true`
    /// boolean. Its payload is JSON with `message` (and usually `errorCode`).
    pub exception: bool,
    pub headers: Vec<(String, EventHeader)>,
    pub payload: Vec<u8>,
}

impl EventStreamFrame {
    pub fn header(&self, name: &str) -> Option<&EventHeader> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// Payload as UTF-8 text. An error frame's payload is JSON, and a `chunk`
    /// frame's payload is the Anthropic SSE-shaped JSON body, so both are text
    /// in practice.
    pub fn payload_text(&self) -> Result<&str> {
        std::str::from_utf8(&self.payload).context("event-stream payload is not UTF-8")
    }
}

/// Streaming frame decoder: frames are boundaries in the byte stream, not
/// network reads, so `push` returns zero or more complete frames and keeps the
/// remainder until it has the next one.
///
/// `max_frame_bytes` bounds buffered input the same way the SSE decoder bounds a
/// frame: a length field is attacker- or bug-controlled, and honouring it
/// unconditionally is an out-of-memory abort instead of an error.
pub struct EventStreamDecoder {
    pending: Vec<u8>,
    max_frame_bytes: usize,
    /// Set once a frame fails validation. Every later call returns the same
    /// error: a desynchronized byte stream cannot be re-aligned by guessing, so
    /// the transport must stop rather than emit a partial transcript.
    failed: Option<String>,
}

impl Default for EventStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// The preamble includes the length fields and the prelude CRC.
const PREAMBLE_BYTES: usize = 12;
/// The prelude CRC covers the two length fields only — bytes `[0..8]` — and not
/// itself. This is the value at offset 8, so it must be validated against the
/// 8-byte window, not the 12-byte prelude.
const PRELUDE_CHECKED_BYTES: usize = 8;
/// A frame's own total-length field must cover its preamble, its headers, its
/// payload and its 4-byte message CRC, so `total >= PRE + header_len + 4`.
const MIN_TRAILER_BYTES: usize = 4;
/// 16 MiB is far above any Bedrock chunk (they are per-event, typically
/// hundreds of bytes) and far below an allocation that would take the process
/// down, so a bogus length field surfaces as this error instead.
pub const MAX_EVENT_STREAM_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EventStreamDecoder {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            max_frame_bytes: MAX_EVENT_STREAM_FRAME_BYTES,
            failed: None,
        }
    }

    /// Lower the frame ceiling (tests, or a caller that knows its model's
    /// maximum event size).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_max_frame_bytes(mut self, max_frame_bytes: usize) -> Self {
        self.max_frame_bytes = max_frame_bytes.max(PREAMBLE_BYTES + MIN_TRAILER_BYTES);
        self
    }

    /// True when the stream ended on an exact frame boundary with nothing
    /// half-decoded left over. A false here means the connection closed
    /// mid-frame, which the transport must not report as a completed answer —
    /// the same rule the SSE decoder (`SseDecoder::is_clean`, `rust/api.rs`)
    /// enforces for SSE.
    pub fn is_clean(&self) -> bool {
        self.pending.is_empty() && self.failed.is_none()
    }

    /// Whether the decoder has poisoned itself (see `failed`).
    pub fn failed(&self) -> bool {
        self.failed.is_some()
    }

    /// Feed bytes; get back every frame they complete.
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<Vec<EventStreamFrame>> {
        let mut frames = Vec::new();
        while let Some(frame) = self.next_frame(&mut bytes)? {
            frames.push(frame);
        }
        Ok(frames)
    }

    /// Consume at most one frame so the caller can interpret its payload before
    /// validating the next frame. The decoder buffers incomplete frames.
    pub(super) fn next_frame(&mut self, bytes: &mut &[u8]) -> Result<Option<EventStreamFrame>> {
        if let Some(reason) = &self.failed {
            bail!("event-stream decode failed: {reason}");
        }
        self.read_frame(bytes).map_err(|error| {
            let reason = format!("{error:#}");
            self.failed = Some(reason.clone());
            anyhow::anyhow!("event-stream decode failed: {reason}")
        })
    }

    fn read_frame(&mut self, bytes: &mut &[u8]) -> Result<Option<EventStreamFrame>> {
        let needed = PREAMBLE_BYTES.saturating_sub(self.pending.len());
        let (prefix, rest) = bytes.split_at(needed.min(bytes.len()));
        self.pending.extend_from_slice(prefix);
        *bytes = rest;
        if self.pending.len() < PREAMBLE_BYTES {
            return Ok(None);
        }
        let total = frame_length(&self.pending, self.max_frame_bytes)?;
        let needed = total - self.pending.len();
        let (body, rest) = bytes.split_at(needed.min(bytes.len()));
        self.pending.extend_from_slice(body);
        *bytes = rest;
        if self.pending.len() < total {
            return Ok(None);
        }
        let body_end = total - MIN_TRAILER_BYTES;
        let message_crc = read_u32(&self.pending, body_end)?;
        let computed = crc32(&self.pending[..body_end]);
        if message_crc != computed {
            bail!(
                "message CRC mismatch (frame claims {message_crc:#010x}, computed {computed:#010x})"
            );
        }
        let frame = decode_frame(&self.pending).context("cannot parse event-stream frame")?;
        self.pending.clear();
        Ok(Some(frame))
    }
}

fn frame_length(prelude: &[u8], limit: usize) -> Result<usize> {
    let total = read_u32(prelude, 0)? as usize;
    let header_len = read_u32(prelude, 4)? as usize;
    if total
        .checked_sub(PREAMBLE_BYTES + MIN_TRAILER_BYTES)
        .is_none_or(|room| header_len > room)
    {
        bail!("frame length {total} does not cover its own headers ({header_len} bytes)");
    }
    if total > limit {
        bail!("event-stream frame of {total} bytes exceeds the {limit} limit");
    }
    let prelude_crc = read_u32(prelude, 8)?;
    let computed = crc32(&prelude[..PRELUDE_CHECKED_BYTES]);
    if prelude_crc != computed {
        bail!("prelude CRC mismatch (frame claims {prelude_crc:#010x}, computed {computed:#010x})");
    }
    Ok(total)
}

/// Decode one complete, CRC-validated frame.
fn decode_frame(bytes: &[u8]) -> Result<EventStreamFrame> {
    let total = read_u32(bytes, 0)? as usize;
    let header_len = read_u32(bytes, 4)? as usize;
    if bytes.len() < total {
        bail!(
            "event-stream frame truncated: {total} bytes claimed, {} present",
            bytes.len()
        );
    }
    let headers_end = PREAMBLE_BYTES + header_len;
    let payload_end = total
        .checked_sub(MIN_TRAILER_BYTES)
        .context("event-stream frame shorter than its CRC")?;
    if headers_end > payload_end {
        bail!(
            "event-stream header length {header_len} runs past the payload start at {payload_end}"
        );
    }
    let mut block = &bytes[PREAMBLE_BYTES..headers_end];
    let mut headers = Vec::new();
    while let Some((&name_len, rest)) = block.split_first() {
        let (name, rest) = rest
            .split_at_checked(usize::from(name_len))
            .context("event-stream header name runs past the header block")?;
        let name = String::from_utf8_lossy(name).into_owned();
        let (&kind, rest) = rest
            .split_first()
            .with_context(|| format!("event-stream header {name:?} has no type byte"))?;
        let (value, consumed) = read_header_value(kind, rest)
            .with_context(|| format!("event-stream header {name:?} value is malformed"))?;
        block = &rest[consumed..];
        headers.push((name, value));
    }
    let event_type = match headers.iter().find(|(name, _)| name == ":event-type") {
        Some((_, EventHeader::String(value))) => Some(value.clone()),
        // An exception frame carries its name in the `:exception-type` header
        // instead; the SDK treats both as the event discriminant.
        None => match headers.iter().find(|(name, _)| name == ":exception-type") {
            Some((_, EventHeader::String(value))) => Some(value.clone()),
            _ => None,
        },
        Some((_, other)) => bail!("event-stream :event-type header is {other:?}, not a string"),
    };
    let content_type = match headers.iter().find(|(name, _)| name == ":content-type") {
        Some((_, EventHeader::String(value))) => Some(value.clone()),
        _ => None,
    };
    // `:message-type` is what the AWS deserializer dispatches on first
    // (`@smithy/eventstream-serde-universal`'s `getUnmarshalledStream.js:17`);
    // every other header is only meaningful once that says `event` or
    // `exception`. Kept as its own field so [`frame_to_json_event`] can refuse a
    // frame whose discriminant is missing instead of guessing from a stray
    // header, and so an unmodeled `error` frame is not reported as model output.
    let message_type = match headers.iter().find(|(name, _)| name == ":message-type") {
        Some((_, EventHeader::String(value))) => Some(value.clone()),
        Some((_, other)) => {
            bail!("event-stream :message-type header is {other:?}, not a string");
        }
        None => None,
    };
    // An exception frame is identified the way the SDK identifies it: by
    // `:message-type: exception`, with `:exception-type` naming which one. An
    // unmodeled `:message-type: error` frame is equally not model output. The
    // older `exception: true` boolean is also honoured because that is what the
    // header-less hand-encoded fixtures in this module use.
    let exception = matches!(message_type.as_deref(), Some("exception" | "error"))
        || headers.iter().any(|(name, _)| name == ":exception-type")
        || matches!(
            headers.iter().find(|(name, _)| name == "exception"),
            Some((_, EventHeader::Bool(true)))
        );
    Ok(EventStreamFrame {
        event_type,
        content_type,
        message_type,
        exception,
        headers,
        payload: bytes[headers_end..payload_end].to_vec(),
    })
}

/// Decode a header value and report how many bytes it consumed.
fn read_header_value(kind: u8, bytes: &[u8]) -> Result<(EventHeader, usize)> {
    Ok(match kind {
        header_type::BOOL_TRUE => (EventHeader::Bool(true), 0),
        header_type::BOOL_FALSE => (EventHeader::Bool(false), 0),
        header_type::BYTE => {
            let value = *bytes.first().context("missing i8 header value")?;
            (EventHeader::Int(i32::from(value as i8)), 1)
        }
        header_type::SHORT => {
            if bytes.len() < 2 {
                bail!("missing i16 header value");
            }
            (
                EventHeader::Int(i32::from(i16::from_be_bytes([bytes[0], bytes[1]]))),
                2,
            )
        }
        header_type::INT => (EventHeader::Int(read_u32(bytes, 0)? as i32), 4),
        header_type::LONG => (EventHeader::Long(read_u64(bytes, 0)? as i64), 8),
        header_type::BYTE_BUF => {
            let len = read_u16(bytes, 0)? as usize;
            if bytes.len() < 2 + len {
                bail!("byte-array header runs past the header block");
            }
            (EventHeader::Bytes(bytes[2..2 + len].to_vec()), 2 + len)
        }
        header_type::STRING => {
            let len = read_u16(bytes, 0)? as usize;
            if bytes.len() < 2 + len {
                bail!("string header runs past the header block");
            }
            let value = String::from_utf8(bytes[2..2 + len].to_vec())
                .context("string header is not UTF-8")?;
            (EventHeader::String(value), 2 + len)
        }
        header_type::TIMESTAMP => (EventHeader::Timestamp(read_u64(bytes, 0)? as i64), 8),
        header_type::UUID => {
            if bytes.len() < 16 {
                bail!("uuid header is truncated");
            }
            let mut value = [0u8; 16];
            value.copy_from_slice(&bytes[..16]);
            (EventHeader::Uuid(value), 16)
        }
        other => bail!("unknown event-stream header type code {other}"),
    })
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .context("event-stream u16 runs past the frame")?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .context("event-stream u32 runs past the frame")?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .context("event-stream u64 runs past the frame")?;
    Ok(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// CRC-32 (IEEE 802.3, reflected polynomial `0xEDB88320`), the checksum AWS
/// event-stream framing uses.
///
/// Named for what it is rather than for the AWS header it validates. The
/// previous implementation computed CRC-32**C** (Castagnoli, `0x82F63B78`),
/// and every test in this module still passed, because
/// [`encode_frame_with_headers`] shared the same wrong function: a matching
/// encoder and decoder agree with each other and disagree with every real
/// provider. Against real Bedrock bytes the prelude check fires as a CRC
/// mismatch, which is what that shared bug looks like from the outside.
///
/// The evidence is the vendor's own published vectors, not this module's
/// output: `crc32_matches_the_aws_event_stream_published_vectors` runs the
/// `empty_message` and `all_headers` frames from
/// `node_modules/@smithy/eventstream-codec/dist-es/TestVectors.fixture.js`
/// (the decoder `@aws-sdk/client-bedrock-runtime` uses, and therefore the one
/// behind legacy's `@anthropic-ai/bedrock-sdk` call at
/// `src/services/api/client.ts:170`). Those bytes decode only under IEEE;
/// under Castagnoli the first prelude mismatches immediately.
///
/// Implemented here rather than pulled in as a dependency: Cargo.toml is not
/// this lane's file, and the table-free bitwise form is a dozen lines and
/// constant-foldable.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Encode one frame, CRCs included. This is the encoder the tests round-trip
/// through; exposing it publicly is also what lets the session lane write a
/// captured transcript frame without re-implementing the format.
/// Encode one model-payload frame (`:event-type: chunk`, the real
/// `InvokeModelWithResponseStream` member name — see
/// [`frame_to_json_event`], which also accepts the older `response` spelling).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn encode_frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    write_string_header(&mut headers, ":message-type", "event");
    write_string_header(&mut headers, ":event-type", event_type);
    write_string_header(&mut headers, ":content-type", "application/json");
    encode_frame_with_headers(&headers, payload)
}

/// Encode one capture-faithful `chunk` frame, the shape
/// `InvokeModelWithResponseStream` actually puts on the wire: the Anthropic
/// event JSON is base64-wrapped in the `bytes` member of the `PayloadPart`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn encode_chunk_frame(event_json: &str) -> Vec<u8> {
    let payload = json!({ "bytes": base64_encode(event_json.as_bytes()) });
    encode_frame("chunk", payload.to_string().as_bytes())
}

/// Encode one shaped Bedrock exception frame (`:message-type: exception` plus
/// the `:exception-type` name), which is how Bedrock reports a model or
/// throttling error mid-stream.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn encode_exception_frame(exception_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    write_string_header(&mut headers, ":message-type", "exception");
    write_string_header(&mut headers, ":exception-type", exception_type);
    write_string_header(&mut headers, ":content-type", "application/json");
    encode_frame_with_headers(&headers, payload)
}

/// Encode one unmodeled `:message-type: error` frame, which is how Bedrock
/// reports a rejection that has no shaped member (a throttle at the edge, a
/// capacity error). The SDK turns this into an `Error` named by `:error-code`
/// and worded by `:error-message` (`getUnmarshalledStream.js:18-22`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn encode_error_frame(error_code: &str, error_message: &str) -> Vec<u8> {
    let mut headers = Vec::new();
    write_string_header(&mut headers, ":message-type", "error");
    write_string_header(&mut headers, ":error-code", error_code);
    write_string_header(&mut headers, ":error-message", error_message);
    encode_frame_with_headers(&headers, &[])
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_string_header(headers: &mut Vec<u8>, name: &str, value: &str) {
    headers.push(name.len() as u8);
    headers.extend_from_slice(name.as_bytes());
    headers.push(header_type::STRING);
    headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
    headers.extend_from_slice(value.as_bytes());
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn encode_frame_with_headers(headers: &[u8], payload: &[u8]) -> Vec<u8> {
    let total = PREAMBLE_BYTES + headers.len() + payload.len() + MIN_TRAILER_BYTES;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    frame.extend_from_slice(&[0u8; 4]); // prelude CRC placeholder
    frame.extend_from_slice(headers);
    frame.extend_from_slice(payload);
    // The prelude CRC covers the two length fields only — bytes [0..8] — and not
    // itself, which is why it is written back only now that the placeholder has
    // its final surroundings.
    let prelude = crc32(&frame[..PRELUDE_CHECKED_BYTES]);
    frame[8..PREAMBLE_BYTES].copy_from_slice(&prelude.to_be_bytes());
    // The message CRC covers every preceding byte of the frame. Nothing has been
    // appended after the payload yet, so `frame` is exactly that range.
    let message = crc32(&frame);
    frame.extend_from_slice(&message.to_be_bytes());
    frame
}

/// Turn one decoded `response` frame's payload into the JSON event a caller can
/// hand to the Anthropic SSE state machine.
///
/// Bedrock's `InvokeModelWithResponseStream` event payload is the JSON encoding
/// of the *event struct*, not of the model output: for the Anthropic models the
/// event has one member, `bytes`, a blob that arrives base64-encoded in JSON and
/// decodes to the same `{"type":"content_block_delta",...}` object the Messages
/// API puts after `data:`. Both shapes are accepted here — a payload that is
/// already a model event, and a `{"bytes": "<base64>"}` wrapper around one —
/// because which one the endpoint sends depends on whether the request went to
/// the JSON- or the binary-transcoded event stream, and guessing wrong must not
/// silently produce an empty answer.
///
/// An exception frame's payload is `{"message": "...", "errorCode": "..."}` (the
/// bedrock-runtime error shapes), which becomes an error string here because it
/// is not model output.
///
/// The frame's discriminant is `:message-type` first, exactly as the SDK reads
/// it: `error` frames are unmodeled errors carrying `:error-code` and
/// `:error-message` (`getUnmarshalledStream.js:18-22`) and are never model
/// output even if they also carry an `:event-type`; `exception` frames are the
/// shaped `*Exception` members. Only an `event` frame with a payload member is
/// translated.
///
/// Frames that carry no usable JSON — a missing `:event-type`, or a payload that
/// is not an object — are rejected rather than skipped, so a stream cannot end
/// "clean" while having silently dropped events.
pub fn frame_to_json_event(frame: &EventStreamFrame) -> Result<String> {
    // `:message-type: error` is the unmodeled-error arm: the SDK builds an Error
    // from `:error-message`, falling back to "UnknownError", and names it from
    // `:error-code`. A Bedrock throttle or capacity rejection arrives this way,
    // so classifying it as model output would turn a failure into a transcript.
    if frame.message_type.as_deref() == Some("error") {
        let detail = frame
            .header(":error-message")
            .and_then(|header| match header {
                EventHeader::String(value) => Some(value.clone()),
                _ => None,
            })
            .unwrap_or_else(|| String::from("UnknownError"));
        let code = frame
            .header(":error-code")
            .and_then(|header| match header {
                EventHeader::String(value) => Some(value.clone()),
                _ => None,
            })
            .unwrap_or_else(|| String::from("unknown_error"));
        bail!(
            "provider SSE error: {}",
            json!({"error": {"type": code, "message": detail}})
        );
    }
    if frame.exception {
        let kind = match frame.header(":exception-type") {
            Some(EventHeader::String(name)) => name.as_str(),
            _ => frame.event_type.as_deref().unwrap_or("unknown_exception"),
        };
        let body = serde_json::from_slice::<Value>(&frame.payload).ok();
        let detail = body
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("provider reported an event-stream exception");
        bail!(
            "provider SSE error: {}",
            json!({"error": {"type": kind, "message": detail}})
        );
    }
    match frame.event_type.as_deref() {
        None => bail!(
            "event-stream frame carries no :event-type header; cannot interpret it as a model event"
        ),
        Some("chunk" | "response") => {
            if frame.message_type.as_deref() != Some("event") {
                bail!("Bedrock chunk frame requires :message-type event");
            }
            let text = unwrap_response_payload(frame)?;
            let value: Value = serde_json::from_str(&text)
                .context("Bedrock chunk frame payload is not a JSON model event")?;
            if !value.is_object() {
                bail!("Bedrock chunk frame payload is not a JSON object");
            }
            Ok(text)
        }
        Some(kind) => bail!(
            "unsupported Bedrock event-stream frame type {kind}; only `chunk`/`response` carry model output"
        ),
    }
}

/// Resolve a model-payload frame's payload to event JSON text, decoding the
/// `{"bytes": base64}` wrapper when present.
///
/// A payload that is not JSON at all is passed through untouched so the caller
/// reports it once, with the canonical "not a JSON model event" message, rather
/// than this helper inventing a second wording for the same defect.
fn unwrap_response_payload(frame: &EventStreamFrame) -> Result<String> {
    let text = frame.payload_text()?.trim();
    if let Ok(mut value) = serde_json::from_str::<Value>(text)
        && let Some(Value::String(encoded)) = value.get_mut("bytes")
    {
        use base64::{
            Engine as _,
            engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
        };

        // Accept folded input and wholly omitted padding. Both engines
        // check unused bits, and STANDARD requires the exact padding suffix.
        encoded.retain(|ch| !ch.is_ascii_whitespace());
        let decoder = if encoded.ends_with('=') {
            &STANDARD
        } else {
            &STANDARD_NO_PAD
        };
        let decoded = decoder
            .decode(encoded.as_bytes())
            .context("Bedrock response frame `bytes` is not valid base64")?;
        return String::from_utf8(decoded)
            .context("Bedrock response frame `bytes` does not decode to UTF-8 JSON");
    }
    Ok(text.to_owned())
}

/// Minimal base64 encoder for the `bytes` blob, so a fixture can produce the
/// exact payload shape `PayloadPart` carries without a second dependency.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3F] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3F] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3F] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3F] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn bedrock_accepts_omitted_padding_but_rejects_malformed_base64() {
    fn decode(encoded: &str) -> Result<String> {
        let payload = json!({ "bytes": encoded }).to_string();
        let wire = encode_frame("chunk", payload.as_bytes());
        let frames = EventStreamDecoder::new().push(&wire)?;
        assert_eq!(frames.len(), 1);
        frame_to_json_event(&frames[0])
    }

    for (encoded, json) in [
        ("e30g", "{} "),
        ("e30=", "{}"),
        ("e30", "{}"),
        ("e30gIA==", "{}  "),
        ("e30gIA", "{}  "),
        (" e3\r\n0=\t", "{}"),
    ] {
        assert_eq!(decode(encoded).unwrap(), json, "{encoded:?}");
    }
    // The old decoder skipped '=' anywhere and silently dropped residual bits.
    for encoded in ["e3=0=", "e30==", "e30gIA=", "e30gA", "e31=", "e31"] {
        let error = decode(encoded).unwrap_err().to_string();
        assert!(error.contains("not valid base64"), "{encoded:?}: {error}");
    }
}
