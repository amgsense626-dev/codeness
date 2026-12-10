//! Push-to-talk session: the worker thread behind `voice:pushToTalk`.
//!
//! Legacy's `useVoice` hook pipes capture callbacks straight into
//! `voiceStreamSTT.ts` on the React event loop. This port has no callback
//! layer and its `finalize` is a blocking wait (up to `stt::SAFETY_TIMEOUT`),
//! so the two halves are joined by a thread instead:
//!
//! * the TUI owns a [`VoiceSession`] and drives it with [`VoiceCommand`]s —
//!   `Start` for `PushToTalkPress`, `Stop` for the key's release (or a press
//!   that arrived while a turn was running);
//! * one worker thread owns the microphone handle ([`CaptureSource`]) and the
//!   [`crate::voice::stt::VoiceStream`]. It feeds audio into the socket,
//!   forwards server events as [`VoiceUpdate`]s, and on `Stop` calls
//!   `finalize` and promotes `take_pending` to a `Final` update — so
//!   `finalize` NEVER runs on the TUI thread, where its 1.5 s no-data / 5 s
//!   safety windows would freeze the frame;
//! * the TUI drains updates with `try_recv` only ([`VoiceSession::poll`]), so
//!   pumping cannot block a frame. The worker writes no stdout and never
//!   touches the turn queue: everything it learns leaves through the channel.
//!
//! The microphone half is [`crate::voice::capture`]: [`production_capture`]
//! opens its `Recorder`, [`preflight`] runs its availability and consent
//! checks for `/voice`, and the tests drive the same worker through capture's
//! `SyntheticCapture` (wrapped so the test can see `stop`).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::voice::capture::{self, CaptureSource};
use crate::voice::gates;
use crate::voice::keyterms;
use crate::voice::language;
use crate::voice::protocol::{self, StreamOptions};
use crate::voice::stt::{self, VoiceEvent};

/// One worker pass waits this long for audio before looking at its command
/// channel and the socket. The same 25 ms `stt::READ_TIMEOUT` the socket read
/// uses, so a hold that produces no audio still drains server frames at the
/// cadence the read timeout sets.
pub const CHUNK_TIMEOUT: Duration = stt::READ_TIMEOUT;

/// How long an idle worker waits for `Start`/`Shutdown` before looping. The
/// worker is idle between holds, so this only bounds how fast a dropped TUI
/// channel is noticed.
pub const IDLE_TIMEOUT: Duration = Duration::from_millis(100);

/// The status row text while the microphone is open.
pub const LISTENING_STATUS: &str = "Listening…";

/// The TUI → worker half. `Start` while already recording is ignored (a second
/// press without a release is not a second take), `Stop` while idle is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCommand {
    Start,
    Stop,
    Shutdown,
}

/// The worker → TUI half. `Ended` always follows `Start`, so the status row can
/// be cleared on every exit path — including a failed connect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceUpdate {
    Interim(String),
    Final(String),
    Error(String),
    Ended,
}

/// Opens one take's microphone. `Fn`, not `FnOnce`: every hold opens a fresh
/// handle, the way legacy's `startRecording` does.
pub type CaptureFactory = Box<dyn Fn() -> Result<Box<dyn CaptureSource>, String> + Send>;

/// The endpoint and bearer one take needs, resolved once per session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    pub url: String,
    pub token: String,
}

/// `SLICE = 32_000` (`useVoice.ts:426`): replay re-frames the buffered audio at
/// 1 s of 16 kHz mono s16le rather than at the 100 ms capture frame.
pub const REPLAY_SLICE: usize = 32_000;

/// Legacy's replay backoff (`useVoice.ts:402` `await sleep(250)`), which clears
/// the same-pod rapid-reconnect race the fresh socket would otherwise hit.
pub const REPLAY_BACKOFF: Duration = Duration::from_millis(250);

/// Legacy's own stated bound for the replay buffer: `32KB/s × ~60s max ≈ 2MB`
/// (`useVoice.ts:245`). Legacy itself never enforces it (its 10-minute path
/// buffers ~20 MB, `useVoice.ts:700`); this port does, because a 2 MB replay is
/// already far past the point where a stuck pod would answer.
pub const REPLAY_BUFFER_LIMIT: usize = 2 * 1024 * 1024;

/// A release flushes capture buffers before `CloseStream`, but a misbehaving
/// source must not keep that loop alive forever. The byte cap matches the
/// replay bound; the chunk cap also covers a source that keeps returning empty
/// chunks.
const STOP_DRAIN_MAX_BYTES: usize = REPLAY_BUFFER_LIMIT;
const STOP_DRAIN_MAX_CHUNKS: usize = 128;
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// One take's audio, kept so a silent drop can be replayed
/// (`fullAudioRef`, `useVoice.ts:241-246`, `:700-703`).
///
/// Legacy only skips buffering in focus mode (`!focusTriggeredRef.current`,
/// `:701`); that mode is unreachable in the shipped CLI (its only production
/// call site passes `focusMode: false`, `useVoiceIntegration.tsx:323`), so every
/// take buffers.
#[derive(Debug, Default)]
pub struct ReplayBuffer {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    overflowed: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ReplayBuffer {
    /// Keep one captured chunk. Empty chunks are not kept, matching the
    /// `if !chunk.is_empty()` gate the send path already applies.
    ///
    /// Overflow evicts whole chunks oldest-first (FIFO), so the buffer always
    /// holds the take's most recent [`REPLAY_BUFFER_LIMIT`] bytes: a long hold
    /// keeps the audio a stuck pod never transcribed instead of a head it may
    /// already have answered, and the frame order of what remains is unchanged.
    pub fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() > REPLAY_BUFFER_LIMIT {
            self.chunks.clear();
            self.bytes = 0;
            self.overflowed = true;
            return;
        }
        while self.bytes + chunk.len() > REPLAY_BUFFER_LIMIT {
            let Some(front) = self.chunks.pop_front() else {
                self.bytes = 0;
                break;
            };
            self.bytes = self.bytes.saturating_sub(front.len());
            self.overflowed = true;
        }
        self.bytes += chunk.len();
        self.chunks.push_back(chunk.to_vec());
    }

    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// Number of chunks held — legacy's `chunkCount` in its replay log.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Bytes held.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// True once the cap forced the oldest chunks out. The take still records
    /// and still replays; the replay just starts later than the hold did.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// `useVoice.ts:426-438`'s re-slicing loop: accumulate chunks into
    /// [`REPLAY_SLICE`]-byte frames, flushing before a chunk that would push the
    /// current slice over. The trailing partial frame is sent as-is, so the last
    /// few hundred milliseconds of a take still reach the server.
    pub fn frames(&self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut slice: Vec<u8> = Vec::with_capacity(REPLAY_SLICE);
        for chunk in &self.chunks {
            let mut offset = 0usize;
            while offset < chunk.len() {
                let room = REPLAY_SLICE - slice.len();
                let take = room.min(chunk.len() - offset);
                slice.extend_from_slice(&chunk[offset..offset + take]);
                offset += take;
                if slice.len() == REPLAY_SLICE {
                    frames.push(std::mem::replace(
                        &mut slice,
                        Vec::with_capacity(REPLAY_SLICE),
                    ));
                }
            }
        }
        if !slice.is_empty() {
            frames.push(slice);
        }
        frames
    }
}

/// Legacy's silent-drop trigger (`useVoice.ts:379-388`), reduced to the terms
/// this port can observe.
///
/// The seven legacy terms map as follows:
///
/// * `finalizeSource === 'no_data_timeout'` — [`stt::FinalizeSource::NoDataTimeout`],
///   i.e. the server accepted audio, sent nothing, and the 1.5 s timer fired.
/// * `hadAudioSignal` — [`capture::has_audio_signal`] over the take's chunks.
/// * `wsConnected` — implied: [`record_once`] only reaches `finalize` after
///   [`stt::connect`] succeeded, and a socket that died first resolves the
///   finalize as `WsClose`, not `NoDataTimeout`.
/// * `!focusTriggered` and `focusFlushedChars === 0` — both are focus-mode terms
///   and focus mode is unreachable here (see [`ReplayBuffer`]), so they are
///   structurally true.
/// * `accumulatedRef.current.trim() === ''` — `final_text` is empty.
/// * `!silentDropRetriedRef.current` — [`record_once`] runs once per hold, so a
///   take can replay at most once.
/// * `fullAudioRef.current.length > 0` — the buffer is non-empty.
pub fn silent_drop_detected(
    source: stt::FinalizeSource,
    had_audio_signal: bool,
    final_text: &str,
    replay: &ReplayBuffer,
) -> bool {
    source == stt::FinalizeSource::NoDataTimeout
        && had_audio_signal
        && final_text.trim().is_empty()
        && !replay.is_empty()
}

impl SessionConfig {
    /// The same two readers `/voice` preflights with: `gates::stream_base_url`
    /// for the endpoint, `gates::access_token` for the bearer.
    ///
    /// The STT language is legacy's `settings.language` — there is no separate
    /// `dictationLanguage`/`voiceLanguage` key in `src/`: `voice.ts:126` and
    /// `useVoice.ts:404,747` all call `normalizeLanguageForSTT` on
    /// `getInitialSettings().language`, the one setting described as
    /// "Preferred language for Claude responses and voice dictation"
    /// (`utils/settings/types.ts:680-681`). [`Self::stt_language`] reads it.
    /// Keyterms are [`keyterms::collect`]'s port of `getVoiceKeyterms()`
    /// (`useVoice.ts:405`), which the push-to-talk path calls with no
    /// recent-files set.
    pub fn from_environment(config_home: &Path) -> Result<Self, String> {
        let base = gates::stream_base_url().map_err(|error| error.to_string())?;
        let token =
            gates::access_token(None, config_home).ok_or_else(|| gates::LOGIN_HINT.to_owned())?;
        let setting = Self::language_setting(config_home);
        let normalized =
            language::normalize_language(setting.as_ref().and_then(serde_json::Value::as_str));
        let keyterms = keyterms::collect(None);
        let options = StreamOptions {
            language: &normalized.code,
            keyterms: &keyterms,
            nova3: false,
        };
        options.validate()?;
        let url = protocol::stream_url(&base, &options);
        Ok(Self { url, token })
    }

    /// `getInitialSettings().language` (`settings.ts:812-815`): the **merged**
    /// chain, not just the user source.
    ///
    /// This used to be `read_user_setting("language")`, which walks the user
    /// files only (`config.rs:3348-3356`). Legacy's `getInitialSettings()` is
    /// `getSettingsWithErrors()`, i.e. every enabled source merged in priority
    /// order — so a `language` set in `.claude/settings.json` (project) or a
    /// managed policy file reached `normalizeLanguageForSTT` in legacy and was
    /// silently ignored here, leaving STT on `en` for a user who had configured
    /// dictation. [`Self::language_setting`] is the merged read.
    fn language_setting(config_home: &Path) -> Option<serde_json::Value> {
        let paths = crate::config::SettingsPaths::for_default_dir(config_home);
        let enabled = crate::config::enabled_setting_sources();
        let policy = crate::config::local_policy_sources(&paths);
        paths.read_setting("language", &enabled, &policy)
    }
}

/// What `/voice`'s enable arm learns before it writes `voiceEnabled`.
///
/// The three shapes are legacy's (`src/commands/voice/voice.ts:56-112`):
/// `Unavailable` is `checkRecordingAvailability().reason` printed verbatim,
/// `Denied` is the `requestMicrophonePermission()` refusal with its
/// per-platform guidance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapturePreflight {
    Ready,
    Unavailable(String),
    Denied,
}

/// `Microphone access is denied. …` (`voice.ts:99-108`).
pub fn microphone_denied_text() -> String {
    let guidance = if cfg!(target_os = "windows") {
        "Settings \u{2192} Privacy \u{2192} Microphone"
    } else if cfg!(target_os = "linux") {
        "your system's audio settings"
    } else {
        "System Settings \u{2192} Privacy & Security \u{2192} Microphone"
    };
    format!("Microphone access is denied. To enable it, go to {guidance}, then run /voice again.")
}

/// `/voice`'s enable preflight.
///
/// The two axes legacy keys on are derived here and passed to
/// [`capture::check_recording_availability`], which owns the message text:
/// `remote` is `CLAUDE_CODE_REMOTE`, `homespace` is
/// `isRunningOnHomespace()` (`USER_TYPE=ant` **and** `COO_RUNNING_ON_HOMESPACE`),
/// and the device count is [`capture::device_count`]. A machine that passes
/// both still has to pass the Windows privacy store
/// ([`capture::microphone_consent`]) before the setting may be written —
/// legacy's `requestMicrophonePermission()` probe (`voice.ts:241-257`).
pub fn preflight() -> CapturePreflight {
    let remote = env_truthy("CLAUDE_CODE_REMOTE");
    let homespace = std::env::var("USER_TYPE").is_ok_and(|value| value.trim() == "ant")
        && env_truthy("COO_RUNNING_ON_HOMESPACE");
    let availability =
        capture::check_recording_availability(remote, homespace, capture::device_count());
    if !availability.available {
        return CapturePreflight::Unavailable(
            availability
                .reason
                .unwrap_or_else(|| capture::NATIVE_AUDIO_MODULE_UNAVAILABLE_REASON.to_owned()),
        );
    }
    if !capture::microphone_consent() {
        return CapturePreflight::Denied;
    }
    CapturePreflight::Ready
}

/// `isEnvTruthy` (`src/utils/envUtils.ts`): absent, empty, `0`, `false`, `no`
/// and `off` are false; anything else is true.
fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let value = value.trim();
        !value.is_empty()
            && !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
    })
}

/// The microphone side of one TUI session: a command channel down, an update
/// channel up, and the thread that owns both devices.
pub struct VoiceSession {
    commands: Sender<VoiceCommand>,
    updates: Receiver<VoiceUpdate>,
    worker: Option<JoinHandle<()>>,
}

impl VoiceSession {
    /// Spawn the worker. The thread idles until the first `Start`.
    pub fn start(config: SessionConfig, capture: CaptureFactory) -> Result<Self, String> {
        let (command_tx, command_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("codeness-voice".to_owned())
            .spawn(move || run_worker(&config, &capture, &command_rx, &update_tx))
            .map_err(|error| format!("could not start the voice worker: {error}"))?;
        Ok(Self {
            commands: command_tx,
            updates: update_rx,
            worker: Some(worker),
        })
    }

    /// [`Self::start`] with the microphone [`production_capture`] provides.
    pub fn start_production(config: SessionConfig) -> Result<Self, String> {
        Self::start(config, Box::new(production_capture))
    }

    /// `PushToTalkPress`: open the microphone and the socket.
    pub fn begin(&self) -> Result<(), String> {
        self.send(VoiceCommand::Start)
    }

    /// `PushToTalkRelease` (or a press swallowed because a turn is running).
    /// Returns immediately; `finalize` runs on the worker.
    pub fn end(&self) {
        let _ = self.commands.send(VoiceCommand::Stop);
    }

    /// Every update queued since the last poll. Never blocks.
    pub fn poll(&self) -> Vec<VoiceUpdate> {
        let mut updates = Vec::new();
        loop {
            match self.updates.try_recv() {
                Ok(update) => updates.push(update),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return updates,
            }
        }
    }

    /// Stop recording, then wait for the worker to leave its loop. Called on
    /// session teardown and by [`Drop`].
    pub fn shutdown(&mut self) {
        let _ = self.commands.send(VoiceCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn send(&self, command: VoiceCommand) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| "the voice worker is no longer running".to_owned())
    }
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_worker(
    config: &SessionConfig,
    capture: &CaptureFactory,
    commands: &Receiver<VoiceCommand>,
    updates: &Sender<VoiceUpdate>,
) {
    loop {
        match commands.recv_timeout(IDLE_TIMEOUT) {
            Ok(VoiceCommand::Start) => {}
            Ok(VoiceCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(VoiceCommand::Stop) | Err(RecvTimeoutError::Timeout) => continue,
        }
        if !record_once(config, capture, commands, updates) {
            return;
        }
    }
}

/// One hold-to-talk take. Returns false when the worker should exit.
fn record_once(
    config: &SessionConfig,
    capture: &CaptureFactory,
    commands: &Receiver<VoiceCommand>,
    updates: &Sender<VoiceUpdate>,
) -> bool {
    let mut source = match capture() {
        Ok(source) => source,
        Err(message) => {
            let _ = updates.send(VoiceUpdate::Error(message));
            let _ = updates.send(VoiceUpdate::Ended);
            return true;
        }
    };
    let mut stream = match stt::connect(&config.url, &config.token) {
        Ok(stream) => stream,
        Err(error) => {
            source.stop();
            let _ = updates.send(VoiceUpdate::Error(error.to_string()));
            let _ = updates.send(VoiceUpdate::Ended);
            return true;
        }
    };
    // Finals already handed to the TUI, so the post-finalize `take_pending`
    // pass below never repeats one.
    let mut forwarded: Vec<String> = Vec::new();
    // Legacy's `fullAudioRef` + `hasAudioSignalRef` for this take.
    let mut replay = ReplayBuffer::default();
    let mut had_audio_signal = false;
    let mut shutdown = false;
    loop {
        match commands.try_recv() {
            // A press while the key is already down: not a second take.
            Ok(VoiceCommand::Start) => {}
            Ok(VoiceCommand::Stop) => {
                // A release that lands before the capture loop's first pass
                // must not drop the audio already queued: flush what the
                // recorder has before CloseStream goes out.
                let deadline = Instant::now() + STOP_DRAIN_TIMEOUT;
                let mut drained_bytes = 0usize;
                for _ in 0..STOP_DRAIN_MAX_CHUNKS {
                    if drained_bytes >= STOP_DRAIN_MAX_BYTES || Instant::now() >= deadline {
                        break;
                    }
                    let Some(chunk) = source.poll_chunk(Duration::ZERO) else {
                        break;
                    };
                    drained_bytes = drained_bytes.saturating_add(chunk.len());
                    if !chunk.is_empty() {
                        observe_audio(&chunk, &mut replay, &mut had_audio_signal);
                        let _ = stream.send_audio(&chunk);
                    }
                }
                break;
            }
            Ok(VoiceCommand::Shutdown) => {
                shutdown = true;
                break;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                shutdown = true;
                break;
            }
        }
        if let Some(chunk) = source.poll_chunk(CHUNK_TIMEOUT) {
            if !chunk.is_empty() {
                observe_audio(&chunk, &mut replay, &mut had_audio_signal);
                let _ = stream.send_audio(&chunk);
            }
        }
        let events = stream.poll();
        forward_events(events, updates, &mut forwarded);
        if !stream.is_connected() {
            break;
        }
    }
    source.stop();
    // The blocking half: `finalize` waits up to `stt::SAFETY_TIMEOUT`. It runs
    // here, never on the caller's thread.
    let finalized = stream.finalize();
    forward_events(stream.take_events(), updates, &mut forwarded);
    // `take_pending` is the accumulated transcript. Whatever already went out
    // as `Final` events is dropped; anything the accumulator still holds (the
    // promotion path) becomes one last `Final`, so no dictated text is lost.
    let pending = stream.take_pending();
    if !pending.is_empty() && pending != forwarded.join(" ").trim() {
        let _ = updates.send(VoiceUpdate::Final(pending.clone()));
        forwarded.push(pending.clone());
    }
    stream.close();
    // Silent-drop replay (`useVoice.ts:373-454`): the server took the audio,
    // the mic carried signal, and finalize timed out with no transcript — the
    // session-sticky backend bug. Re-send the take's audio on a fresh socket
    // once and read the transcript off that. `replay_take` emits the `Final`
    // itself, so nothing is assigned here.
    if silent_drop_detected(finalized, had_audio_signal, &pending, &replay) {
        let _ = replay_take(config, &replay, updates, &mut forwarded);
    }
    let _ = updates.send(VoiceUpdate::Ended);
    !shutdown
}

/// Record one chunk's presence in the replay buffer and note whether the take
/// has carried signal yet. Both are legacy's per-chunk work at
/// `useVoice.ts:700-713`, minus the visualizer.
fn observe_audio(chunk: &[u8], replay: &mut ReplayBuffer, had_audio_signal: &mut bool) {
    replay.push(chunk);
    if !*had_audio_signal && capture::has_audio_signal(chunk) {
        *had_audio_signal = true;
    }
}

/// One replay attempt on a fresh socket (`useVoice.ts:401-452`).
///
/// Returns the replayed transcript when it produced one. `None` covers every
/// way the attempt can fail to help: a connect refusal, a socket that died
/// mid-replay, and a server that drops the replayed audio too. The caller has
/// already stopped recording, so a failed replay stays silent — it must not
/// turn a blank transcript into an error the user sees.
fn replay_take(
    config: &SessionConfig,
    replay: &ReplayBuffer,
    updates: &Sender<VoiceUpdate>,
    forwarded: &mut Vec<String>,
) -> Option<String> {
    // Legacy's 250 ms backoff before redialing, for the same-pod reconnect race.
    thread::sleep(REPLAY_BACKOFF);
    let mut stream = stt::connect(&config.url, &config.token).ok()?;
    for frame in replay.frames() {
        if !stream.send_audio(&frame) {
            stream.close();
            return None;
        }
    }
    forward_events(stream.poll(), updates, forwarded);
    let _ = stream.finalize();
    forward_events(stream.take_events(), updates, forwarded);
    let text = stream.take_pending();
    stream.close();
    if text.trim().is_empty() {
        return None;
    }
    if text != forwarded.join(" ").trim() {
        let _ = updates.send(VoiceUpdate::Final(text.clone()));
        forwarded.push(text.clone());
    }
    Some(text)
}

fn forward_events(
    events: Vec<VoiceEvent>,
    updates: &Sender<VoiceUpdate>,
    forwarded: &mut Vec<String>,
) {
    for event in events {
        let update = match event {
            VoiceEvent::Interim(text) => VoiceUpdate::Interim(text),
            VoiceEvent::Final(text) => {
                forwarded.push(text.clone());
                VoiceUpdate::Final(text)
            }
            VoiceEvent::TranscriptError(message)
            | VoiceEvent::ServerError(message)
            | VoiceEvent::ReadError(message) => VoiceUpdate::Error(message),
            // A clean close carries no message; a non-zero code is the one
            // failure the client does not turn into a `ReadError`.
            VoiceEvent::Closed(Some(code)) if code != 1000 => {
                VoiceUpdate::Error(format!("voice stream closed with code {code}"))
            }
            VoiceEvent::Closed(_) => continue,
        };
        let _ = updates.send(update);
    }
}

/// The microphone [`VoiceSession::start_production`] opens: capture's own
/// `waveIn` recorder, which already implements [`CaptureSource`].
pub fn production_capture() -> Result<Box<dyn CaptureSource>, String> {
    capture::Recorder::open()
        .map(|recorder| Box::new(recorder) as Box<dyn CaptureSource>)
        .map_err(|error| error.to_string())
}

































































































































































































































































































































 
