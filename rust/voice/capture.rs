//! Windows microphone capture for `/voice` push-to-talk.
//!
//! Legacy (`src/services/voice.ts:335-500`) records through the
//! `audio-capture` N-API addon (cpal) and only falls back to `arecord`/SoX on
//! Linux. This port calls `winmm.dll` directly: `waveIn*` is the OS capture API
//! cpal wraps on Windows, so the port needs no new dependency. The FFI
//! declaration style follows [`crate::image_paste`] — a raw `#[link]` block of
//! `unsafe extern "system"` functions over `#[repr(C)]` structs.
//!
//! The shape is a pump, not a callback. Legacy's `startNativeRecording(onData)`
//! pushes chunks into a Node event loop; the Rust CLI has no audio thread, so
//! the caller drives [`Recorder::poll_chunk`]. Four 100 ms buffers are queued
//! up front, which gives a busy caller 400 ms of slack before the driver starts
//! dropping audio.
//!
//! Everything except [`Recorder`], [`device_count`] and [`microphone_consent`]
//! is a pure function or a table so the preflights and the wire conversion can
//! be tested without a sound card. [`SyntheticCapture`] is the injectable
//! stand-in those tests use; it never opens a device.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::fmt;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

/// `RECORDING_SAMPLE_RATE` (`voice.ts:45`) — the `sample_rate=16000` the
/// `voice_stream` query advertises (`voiceStreamSTT.ts:24`).
pub const RECORDING_SAMPLE_RATE: u32 = 16_000;

/// `RECORDING_CHANNELS` (`voice.ts:46`).
pub const RECORDING_CHANNELS: u16 = 1;

/// Bytes per sample on the wire: `linear16` is signed 16-bit little-endian,
/// which is also `WAVE_FORMAT_PCM` at `wBitsPerSample = 16`.
pub const BYTES_PER_SAMPLE: usize = 2;

/// Buffers queued with the driver. Legacy's cpal callback size is driver
/// chosen; four fixed 100 ms buffers make the latency and the slack explicit.
pub const BUFFER_COUNT: usize = 4;

/// One buffer's duration in milliseconds (`BUFFER_COUNT` × this = 400 ms of
/// slack between polls).
pub const BUFFER_DURATION_MS: u32 = 100;

/// How long [`Recorder::poll_chunk`] sleeps between `WHDR_DONE` sweeps.
pub const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// The backend [`Recorder::open`] uses. Named so a caller can log which
/// capture implementation a session got; [`SyntheticCapture`] is the other
/// implementation of [`CaptureSource`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_BACKEND: &str = "winmm";

// ---------------------------------------------------------------------------
// winmm FFI
// ---------------------------------------------------------------------------

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_MAPPER: u32 = u32::MAX;
/// `CALLBACK_NULL`: no callback, the caller polls. The same value is passed as
/// the callback pointer (`dwCallback`), `dwInstance` and `fdwOpen`.
const CALLBACK_NULL: u32 = 0;
const MMSYSERR_NOERROR: u32 = 0;
const WHDR_DONE: u32 = 0x0000_0001;
const WHDR_PREPARED: u32 = 0x0000_0002;

/// `WAVEFORMATEX`. `cb_size` is 0 for PCM, which is why this is a complete
/// `WAVEFORMATEX` rather than a variable-length `WAVEFORMATEXTENSIBLE`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct WaveFormatEx {
    pub w_format_tag: u16,
    pub n_channels: u16,
    pub n_samples_per_sec: u32,
    pub n_avg_bytes_per_sec: u32,
    pub n_block_align: u16,
    pub w_bits_per_sample: u16,
    pub cb_size: u16,
}

impl WaveFormatEx {
    /// 16-bit PCM with the caller's rate and channel count.
    pub fn pcm(sample_rate: u32, channels: u16) -> Self {
        let block_align = channels.saturating_mul(BYTES_PER_SAMPLE as u16);
        Self {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: channels,
            n_samples_per_sec: sample_rate,
            n_avg_bytes_per_sec: sample_rate.saturating_mul(u32::from(block_align)),
            n_block_align: block_align,
            w_bits_per_sample: (BYTES_PER_SAMPLE as u16) * 8,
            cb_size: 0,
        }
    }
}

impl Default for WaveFormatEx {
    fn default() -> Self {
        Self::pcm(RECORDING_SAMPLE_RATE, RECORDING_CHANNELS)
    }
}

/// `WAVEHDR`. The driver owns `dw_flags`/`dw_bytes_recorded` while the buffer
/// is queued and writes them back before it sets `WHDR_DONE`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct WaveHdr {
    pub lp_data: *mut u8,
    pub dw_buffer_length: u32,
    pub dw_bytes_recorded: u32,
    pub dw_user: usize,
    pub dw_flags: u32,
    pub dw_loops: u32,
    pub lp_next: *mut WaveHdr,
    pub reserved: usize,
}

impl WaveHdr {
    /// A header pointing at no buffer. `lpData` is set once [`Recorder::open`]
    /// has the owned buffers; until then a null data pointer is the only valid
    /// value.
    pub fn zeroed() -> Self {
        Self {
            lp_data: null_mut(),
            dw_buffer_length: 0,
            dw_bytes_recorded: 0,
            dw_user: 0,
            dw_flags: 0,
            dw_loops: 0,
            lp_next: null_mut(),
            reserved: 0,
        }
    }

    pub fn is_done(&self) -> bool {
        self.dw_flags & WHDR_DONE != 0
    }
}

impl Default for WaveHdr {
    fn default() -> Self {
        Self::zeroed()
    }
}

fn header_size() -> u32 {
    std::mem::size_of::<WaveHdr>() as u32
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveInGetNumDevs() -> u32;
    fn waveInOpen(
        handle: *mut *mut c_void,
        device: u32,
        format: *const WaveFormatEx,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> u32;
    fn waveInPrepareHeader(handle: *mut c_void, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInAddBuffer(handle: *mut c_void, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInStart(handle: *mut c_void) -> u32;
    fn waveInStop(handle: *mut c_void) -> u32;
    fn waveInReset(handle: *mut c_void) -> u32;
    fn waveInUnprepareHeader(handle: *mut c_void, header: *mut WaveHdr, size: u32) -> u32;
    fn waveInClose(handle: *mut c_void) -> u32;
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why [`Recorder::open`] or a buffer recycle failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// `waveInGetNumDevs() == 0`: the machine (or the CI runner) has no input
    /// device. Legacy's Windows branch maps this to the "native audio module"
    /// message because a `cpal` host with no device fails to load there too.
    NoDevice,
    /// `waveInOpen` returned a non-zero `MMRESULT` (device busy, privacy
    /// store refusal, unsupported format).
    OpenFailed(u32),
    /// `waveInPrepareHeader` refused one of the four buffers.
    PrepareFailed(u32),
    /// `waveInAddBuffer` refused an already-prepared buffer.
    AddBufferFailed(u32),
    /// `waveInStart` refused to start capture.
    StartFailed(u32),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDevice => write!(formatter, "no audio input device is available"),
            Self::OpenFailed(code) => write!(formatter, "waveInOpen failed (MMRESULT {code})"),
            Self::PrepareFailed(code) => {
                write!(formatter, "waveInPrepareHeader failed (MMRESULT {code})")
            }
            Self::AddBufferFailed(code) => {
                write!(formatter, "waveInAddBuffer failed (MMRESULT {code})")
            }
            Self::StartFailed(code) => write!(formatter, "waveInStart failed (MMRESULT {code})"),
        }
    }
}

impl std::error::Error for CaptureError {}

// ---------------------------------------------------------------------------
// Capture sources
// ---------------------------------------------------------------------------

/// The pump every capture implementation exposes.
///
/// `poll_chunk` returns one s16le frame of interleaved audio at
/// [`RECORDING_SAMPLE_RATE`]/[`RECORDING_CHANNELS`] (3200 bytes for 100 ms), or
/// `None` once stopped or when `timeout` expires first. `stop` is idempotent.
pub trait CaptureSource {
    fn poll_chunk(&mut self, timeout: Duration) -> Option<Vec<u8>>;
    fn stop(&mut self);
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn is_active(&self) -> bool;
}

/// Number of bytes one 100 ms buffer holds for a rate/channel pair.
pub fn buffer_bytes(sample_rate: u32, channels: u16) -> usize {
    let frames = (u64::from(sample_rate) * u64::from(BUFFER_DURATION_MS) / 1000) as usize;
    frames
        .saturating_mul(usize::from(channels))
        .saturating_mul(BYTES_PER_SAMPLE)
}

/// A live `waveIn` device.
///
/// The queued header pointers point into the heap allocations owned by
/// `buffers`, so moving the `Recorder` is safe; the allocations never move
/// while the device is open.
#[derive(Default)]
pub struct Recorder {
    handle: Option<*mut c_void>,
    headers: Vec<WaveHdr>,
    buffers: Vec<Vec<u8>>,
}

impl Recorder {
    /// Open `WAVE_MAPPER` for 16 kHz/16-bit/mono with `CALLBACK_NULL` and
    /// queue [`BUFFER_COUNT`] 100 ms buffers.
    pub fn open() -> Result<Self, CaptureError> {
        if device_count() == 0 {
            return Err(CaptureError::NoDevice);
        }
        let format = WaveFormatEx::pcm(RECORDING_SAMPLE_RATE, RECORDING_CHANNELS);
        let mut handle: *mut c_void = null_mut();
        let opened = unsafe {
            waveInOpen(
                &mut handle,
                WAVE_MAPPER,
                &format,
                CALLBACK_NULL as usize,
                CALLBACK_NULL as usize,
                CALLBACK_NULL,
            )
        };
        if opened != MMSYSERR_NOERROR {
            return Err(CaptureError::OpenFailed(opened));
        }
        if handle.is_null() {
            // `waveInOpen` reports success but hands back nothing: treat it as
            // a failed open rather than dereferencing a null device.
            return Err(CaptureError::OpenFailed(MMSYSERR_NOERROR));
        }

        let length = buffer_bytes(RECORDING_SAMPLE_RATE, RECORDING_CHANNELS);
        let mut buffers = vec![vec![0u8; length]; BUFFER_COUNT];
        let mut headers = vec![WaveHdr::zeroed(); BUFFER_COUNT];
        for index in 0..BUFFER_COUNT {
            let header = &mut headers[index];
            header.lp_data = buffers[index].as_mut_ptr();
            header.dw_buffer_length = length as u32;
            let prepared = unsafe { waveInPrepareHeader(handle, header, header_size()) };
            if prepared != MMSYSERR_NOERROR {
                abort_open(handle, &mut headers[..index]);
                return Err(CaptureError::PrepareFailed(prepared));
            }
            let added = unsafe { waveInAddBuffer(handle, header, header_size()) };
            if added != MMSYSERR_NOERROR {
                abort_open(handle, &mut headers[..=index]);
                return Err(CaptureError::AddBufferFailed(added));
            }
        }
        let started = unsafe { waveInStart(handle) };
        if started != MMSYSERR_NOERROR {
            abort_open(handle, &mut headers);
            return Err(CaptureError::StartFailed(started));
        }
        Ok(Self {
            handle: Some(handle),
            headers,
            buffers,
        })
    }

    /// Bytes per queued buffer.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn buffer_length(&self) -> usize {
        self.buffers.first().map_or(0, Vec::len)
    }

    /// Wait up to `timeout` for a completed buffer, copy it out and requeue it.
    ///
    /// A timeout of [`Duration::ZERO`] performs exactly one sweep, which is
    /// what a caller that already blocks elsewhere wants.
    pub fn poll_chunk(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let handle = self.handle?;
            if handle.is_null() {
                return None;
            }
            for index in 0..self.headers.len() {
                if !self.headers[index].is_done() {
                    continue;
                }
                let recorded = self.headers[index].dw_bytes_recorded as usize;
                let recorded = recorded.min(self.buffers[index].len());
                let bytes = self.buffers[index][..recorded].to_vec();
                // A short read means the device was reset mid-buffer; the
                // buffer is requeued either way so the ring keeps turning.
                if !self.requeue(index) {
                    self.stop();
                    return None;
                }
                return Some(bytes);
            }
            let now = Instant::now();
            if deadline.is_some_and(|deadline| now >= deadline) {
                return None;
            }
            let sleep = match deadline {
                Some(deadline) => POLL_INTERVAL.min(deadline.saturating_duration_since(now)),
                None => POLL_INTERVAL,
            };
            std::thread::sleep(sleep);
        }
    }

    /// `waveInStop` + `waveInReset`, unprepare the four buffers, `waveInClose`.
    /// Idempotent; also runs from `Drop`.
    pub fn stop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        unsafe {
            waveInStop(handle);
            waveInReset(handle);
        }
        for header in &mut self.headers {
            if header.dw_flags & WHDR_PREPARED != 0 {
                unsafe {
                    waveInUnprepareHeader(handle, header, header_size());
                }
            }
        }
        unsafe {
            waveInClose(handle);
        }
    }

    fn requeue(&mut self, index: usize) -> bool {
        let Some(handle) = self.handle else {
            return false;
        };
        let length = self.buffers[index].len() as u32;
        let pointer = self.buffers[index].as_mut_ptr();
        let header = &mut self.headers[index];
        header.dw_flags &= !WHDR_DONE;
        header.dw_bytes_recorded = 0;
        header.dw_buffer_length = length;
        header.lp_data = pointer;
        if header.dw_flags & WHDR_PREPARED == 0 {
            let prepared = unsafe { waveInPrepareHeader(handle, header, header_size()) };
            if prepared != MMSYSERR_NOERROR {
                return false;
            }
        }
        unsafe { waveInAddBuffer(handle, header, header_size()) == MMSYSERR_NOERROR }
    }
}

impl CaptureSource for Recorder {
    fn poll_chunk(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        Recorder::poll_chunk(self, timeout)
    }

    fn stop(&mut self) {
        Recorder::stop(self);
    }

    fn is_active(&self) -> bool {
        self.handle.is_some()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Unprepare whatever was prepared and close the device after a failed open.
fn abort_open(handle: *mut c_void, headers: &mut [WaveHdr]) {
    unsafe {
        waveInReset(handle);
        for header in headers {
            if header.dw_flags & WHDR_PREPARED != 0 {
                waveInUnprepareHeader(handle, header, header_size());
            }
        }
        waveInClose(handle);
    }
}

/// `waveInGetNumDevs()`: the number of input devices this process can see.
/// The privacy store can still refuse a device that is counted here.
pub fn device_count() -> u32 {
    unsafe { waveInGetNumDevs() }
}

// ---------------------------------------------------------------------------
// Injectable synthetic source
// ---------------------------------------------------------------------------

/// A device-free [`CaptureSource`] over pre-recorded s16le chunks.
///
/// Tests and CI use this so capture wiring is exercised without a sound card
/// (and without flashing a microphone indicator). `poll_chunk` ignores its
/// timeout: chunks are already available, exactly like a driver that always
/// has a completed buffer queued.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SyntheticCapture {
    chunks: VecDeque<Vec<u8>>,
    stopped: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SyntheticCapture {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            chunks: chunks.into(),
            stopped: false,
        }
    }

    /// Split mono samples into 100 ms chunks of [`RECORDING_SAMPLE_RATE`] s16le,
    /// the same framing [`Recorder`] produces.
    pub fn from_pcm(samples: &[i16]) -> Self {
        let frames_per_chunk =
            (RECORDING_SAMPLE_RATE as usize * BUFFER_DURATION_MS as usize) / 1000;
        let mut chunks = Vec::new();
        for frame in samples.chunks(frames_per_chunk.max(1)) {
            let mut bytes = Vec::with_capacity(frame.len() * BYTES_PER_SAMPLE);
            for sample in frame {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            chunks.push(bytes);
        }
        Self::new(chunks)
    }

    /// Number of chunks still queued.
    pub fn remaining(&self) -> usize {
        self.chunks.len()
    }
}

impl CaptureSource for SyntheticCapture {
    fn poll_chunk(&mut self, _timeout: Duration) -> Option<Vec<u8>> {
        if self.stopped {
            return None;
        }
        self.chunks.pop_front()
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.chunks.clear();
    }

    fn is_active(&self) -> bool {
        !self.stopped
    }
}

// ---------------------------------------------------------------------------
// PCM helpers
// ---------------------------------------------------------------------------

/// Linear-interpolation resampler over signed 16-bit samples.
///
/// The output length is `samples.len() * to / from` (floor), so 48 kHz →
/// 16 kHz drops two of every three samples and 8 kHz → 16 kHz doubles. A
/// zero/empty input has no defined length and returns empty; `from == to`
/// returns the input unchanged rather than round-tripping through floats.
///
/// Production-dead: no port call site resamples. [`Recorder::open`] is the only
/// capture path and it hardcodes 16 kHz mono (`capture.rs:252`), and legacy's
/// cpal recorder also records 16 kHz mono (`src/services/voice.ts:40-41`), so
/// legacy has no resample call site either. Reached only through
/// [`to_protocol_pcm`] and the tests below; kept as an injection-only seam.
#[allow(dead_code)]
pub fn resample_linear_i16(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if samples.is_empty() || from == 0 || to == 0 {
        return Vec::new();
    }
    if from == to {
        return samples.to_vec();
    }
    let out_len = (samples.len() as u64 * u64::from(to) / u64::from(from)) as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let last = samples.len() - 1;
    let step = f64::from(from) / f64::from(to);
    let mut out = Vec::with_capacity(out_len);
    for index in 0..out_len {
        let position = index as f64 * step;
        let lower = position.floor() as usize;
        if lower >= last {
            out.push(samples[last]);
            continue;
        }
        let fraction = position - lower as f64;
        let a = f64::from(samples[lower]);
        let b = f64::from(samples[lower + 1]);
        let value = (a + (b - a) * fraction).round();
        out.push(value.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16);
    }
    out
}

/// Fold interleaved channels to mono and resample to the protocol's fixed
/// 16 kHz/`linear16` format.
///
/// Channel folding is the arithmetic mean of each frame (legacy's cpal path
/// records mono, so this only matters for an injected stereo source); a
/// trailing partial frame is dropped, as `arecord -c 2` output would be. A
/// `rate` of 0 cannot be resampled and returns the folded samples.
///
/// Production-dead: [`Recorder::open`] is the only capture path and it hardcodes
/// 16 kHz mono (`capture.rs:252`), matching legacy's cpal recorder
/// (`src/services/voice.ts:40-41`); legacy has no resample call site either.
/// Kept as an injection-only seam for a non-16 kHz source; test-only.
#[allow(dead_code)]
pub fn to_protocol_pcm(interleaved: &[i16], channels: u16, rate: u32) -> Vec<i16> {
    let channels = usize::from(channels.max(1));
    let mono: Vec<i16> = if channels == 1 {
        interleaved.to_vec()
    } else {
        interleaved
            .chunks_exact(channels)
            .map(|frame| {
                let sum: i64 = frame.iter().map(|sample| i64::from(*sample)).sum();
                (sum / frame.len() as i64) as i16
            })
            .collect()
    };
    if rate == 0 || rate == RECORDING_SAMPLE_RATE {
        return mono;
    }
    resample_linear_i16(&mono, rate, RECORDING_SAMPLE_RATE)
}

/// RMS of an s16le byte slice, normalized to `0.0..=1.0` (full scale is
/// 32768). An empty slice and a trailing odd byte are ignored, so a caller can
/// feed driver chunks without aligning them first.
///
/// Correctly absent from production: legacy's RMS (`src/hooks/useVoice.ts:182-195`)
/// divides by 2000 and only feeds the React input-level visualizer, which this
/// CLI does not port (SCOPE_FROZEN 8), so there is no consumer to wire. The
/// scale here differs on purpose (full scale is 32768). Test-only seam.
#[allow(dead_code)]
pub fn rms_level(pcm: &[u8]) -> f32 {
    let samples = pcm.chunks_exact(BYTES_PER_SAMPLE);
    let count = samples.len();
    if count == 0 {
        return 0.0;
    }
    let sum: f64 = samples
        .map(|pair| {
            let value = f64::from(i16::from_le_bytes([pair[0], pair[1]]));
            value * value
        })
        .sum();
    ((sum / count as f64).sqrt() / 32768.0).min(1.0) as f32
}

/// The signal floor `hasAudioSignalRef` is set at: `level > 0.01`
/// (`src/hooks/useVoice.ts:711`), where `level` is [`compute_level`]'s value.
pub const AUDIO_SIGNAL_THRESHOLD: f32 = 0.01;

/// `computeLevel` (`src/hooks/useVoice.ts:185-197`), the sqrt curve included.
///
/// Legacy feeds the visualizer with this value and reuses it for
/// `hasAudioSignalRef`; the visualizer is not ported (see [`rms_level`]) but the
/// signal test is, because silent-drop replay triggers on it. The divisor is
/// legacy's 2000, not full scale, so a whisper registers as signal here exactly
/// as it does in legacy — using [`rms_level`]'s 32768 scale would classify the
/// same audio as silence and make replay unreachable.
pub fn compute_level(pcm: &[u8]) -> f32 {
    let samples = pcm.len() >> 1;
    if samples == 0 {
        return 0.0;
    }
    let mut sum_sq: f64 = 0.0;
    for pair in pcm.chunks_exact(BYTES_PER_SAMPLE) {
        let value = f64::from(i16::from_le_bytes([pair[0], pair[1]]));
        sum_sq += value * value;
    }
    let rms = (sum_sq / samples as f64).sqrt();
    let normalized = (rms / 2000.0).min(1.0);
    normalized.sqrt() as f32
}

/// Legacy's `hasAudioSignalRef` test: at least one chunk of this take carried
/// real signal (`level > 0.01`). The empty and silent cases are both `false`,
/// which is what keeps a dead microphone from being replay-eligible.
pub fn has_audio_signal(pcm: &[u8]) -> bool {
    compute_level(pcm) > AUDIO_SIGNAL_THRESHOLD
}

// ---------------------------------------------------------------------------
// Preflights (voice.ts:190-328)
// ---------------------------------------------------------------------------

/// Legacy's `'Voice mode requires the native audio module (not loaded)'`
/// (`voice.ts:205`). On Windows that module was cpal; here `winmm` is the
/// native backend, so the message covers "no `waveIn` device".
pub const NATIVE_AUDIO_MODULE_MISSING: &str =
    "Voice mode requires the native audio module (not loaded)";

/// Legacy's remote/homespace refusal (`voice.ts:264-265`), byte-for-byte.
pub const REMOTE_NO_MICROPHONE_REASON: &str = "Voice mode requires microphone access, but no audio device is available in this environment.\n\nTo use voice mode, run Claude Code locally instead.";

/// Legacy's Windows refusal (`voice.ts:279-280`), byte-for-byte.
pub const NATIVE_AUDIO_MODULE_UNAVAILABLE_REASON: &str =
    "Voice recording requires the native audio module, which could not be loaded.";

/// `checkVoiceDependencies()` (`voice.ts:190-227`): the Windows build has no
/// fallback backend, so the answer is "the native capture path is usable" or
/// nothing. `install_command` stays `None`, as on `win32` in legacy.
///
/// Production-dead: nothing outside this module's tests constructs it (see
/// [`check_voice_dependencies`]). Test-only seam; do not wire.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceDependencies {
    pub available: bool,
    pub missing: Vec<String>,
    pub install_command: Option<String>,
}

/// `checkVoiceDependencies()` with the `waveIn` device probe injected.
///
/// Production-dead: `/voice`'s enable preflight is `session`'s check
/// (`rust/voice/session.rs:140-143`), which routes through
/// [`check_recording_availability`]; on `win32` legacy's probe
/// (`src/commands/voice/voice.ts:86`) already fails that check, so this
/// dependency probe is subsumed. Test-only seam; do not wire without a caller.
#[allow(dead_code)]
pub fn check_voice_dependencies(device_count: u32) -> VoiceDependencies {
    if device_count > 0 {
        return VoiceDependencies {
            available: true,
            missing: Vec::new(),
            install_command: None,
        };
    }
    VoiceDependencies {
        available: false,
        missing: vec![NATIVE_AUDIO_MODULE_MISSING.to_owned()],
        install_command: None,
    }
}

/// `RecordingAvailability` (`voice.ts:231-234`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordingAvailability {
    pub available: bool,
    pub reason: Option<String>,
}

/// `checkRecordingAvailability()` (`voice.ts:259-328`) for this platform.
///
/// The three axes legacy keys on are injected: `remote`
/// (`CLAUDE_CODE_REMOTE`), `homespace` (`isRunningOnHomespace()`), and the
/// `waveIn` device count standing in for
/// `isNativeAudioAvailable()`. Remote and homespace are checked first, exactly
/// as in legacy, so a remote session reports the "no audio device in this
/// environment" reason even when a local device exists.
pub fn check_recording_availability(
    remote: bool,
    homespace: bool,
    device_count: u32,
) -> RecordingAvailability {
    if remote || homespace {
        return RecordingAvailability {
            available: false,
            reason: Some(REMOTE_NO_MICROPHONE_REASON.to_owned()),
        };
    }
    if device_count > 0 {
        return RecordingAvailability {
            available: true,
            reason: None,
        };
    }
    RecordingAvailability {
        available: false,
        reason: Some(NATIVE_AUDIO_MODULE_UNAVAILABLE_REASON.to_owned()),
    }
}

/// `HKCU\...\CapabilityAccessManager\ConsentStore\microphone` — the per-user
/// Windows microphone privacy setting (`Value` is `Allow`, `Deny` or
/// `PromptOnAccess`).
pub const MICROPHONE_CONSENT_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

/// The `Value` of [`MICROPHONE_CONSENT_KEY`].
pub const MICROPHONE_CONSENT_VALUE: &str = "Value";

/// Whether the Windows privacy store allows microphone access for this user.
///
/// An unset key/value — the normal case on a machine nobody has configured —
/// is treated as allowed, matching the Windows default (`PromptOnAccess`)
/// rather than blocking voice on a missing setting. Any registry error is also
/// treated as unset; the capture open is the authoritative check and reports
/// its own failure.
pub fn microphone_consent() -> bool {
    let value = crate::config::read_windows_registry_settings(
        MICROPHONE_CONSENT_KEY,
        MICROPHONE_CONSENT_VALUE,
    )
    .ok()
    .flatten();
    microphone_consent_from(value.as_deref())
}

/// [`microphone_consent`] with the registry value injected.
pub fn microphone_consent_from(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None => true,
        Some(value) if value.is_empty() => true,
        Some(value) => !value.eq_ignore_ascii_case("deny"),
    }
}

















































































































































































































































































































































































































































 
