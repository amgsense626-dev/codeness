//! Voice mode scaffolding: the blocking `voice_stream` STT client, its wire
//! protocol, language normalization, the Windows microphone capture layer and
//! the gates `/voice` preflights.
//!
//! Legacy `src/services/voiceStreamSTT.ts` is a WebSocket client over a `ws`
//! socket with an event loop; this port is synchronous (connect, `send_audio`,
//! `poll`, `finalize`) because the Rust CLI has no audio capture thread to
//! drive callbacks. Protocol constants, the query string and the transcript
//! accumulator are in [`protocol`]; the Deepgram language allowlist is in
//! [`language`]; STT keyterm selection is in [`keyterms`]; token/base-URL
//! resolution is in [`gates`]; the socket lives in [`stt`].
//!
//! [`capture`] is the Windows half of `src/services/voice.ts`: `winmm`'s
//! `waveIn*` records 16 kHz/16-bit/mono without a new dependency, and the
//! module also carries the dependency/availability preflights, the microphone
//! privacy-store check and the s16le helpers [`stt`] consumes. Legacy's
//! `arecord`/SoX fallbacks stay unported: this build is Windows-only.

pub mod capture;
pub mod gates;
pub mod keyterms;
pub mod language;
pub mod protocol;
pub mod session;
pub mod stt;

#[cfg(test)]
mod tests;

/// Serialises every loopback-driven voice test in this module: on a loaded
/// host Winsock reset a just-accepted connection (10053/10054) when several
/// tests bound sockets at once, which made the wire assertions flaky.
#[cfg(test)]
pub(crate) fn loopback_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}


          








 
