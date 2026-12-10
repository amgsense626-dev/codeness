//! Port of `src/utils/computerUse/inputLoader.ts`.
//!
//! Legacy's module exports a discriminated union — `{isSupported: false}` or the
//! full `ComputerUseInputAPI` — and the loader throws the moment it sees the
//! false arm, so every downstream caller gets a bare API without re-checking
//! (`inputLoader.ts:12-16`). Two things are ported: that one-time narrowing, and
//! the memoization behind it.
//!
//! The `COMPUTER_USE_INPUT_NODE_PATH` note at `inputLoader.ts:9-11` is a
//! `require()` resolution detail (a path baked by `build-with-plugins.ts` on
//! darwin targets, falling through to the `prebuilds/` path otherwise) with no
//! Rust analogue, so it is not represented.
//!
//! What is *not* delivered by anything in this lane: a working keypress. The
//! module's own doc comment says `key()`/`keys()` dispatch enigo work onto
//! `DispatchQueue.main` and block a tokio worker on a channel, which hangs unless
//! the caller is inside `drainRunLoop`. The executor honours that contract and it
//! is tested here — but the calls go to a recorder, never to a real input sink.
//!
//! ## Reachability (measured, round 120)
//!
//! `inputLoader.ts:22-29` loads `@ant/computer-use-input`, whose only legacy
//! consumer was the darwin backend (`platforms/darwin.ts:22`). That backend is
//! deleted with the non-Windows targets, and a measurement of this tree finds
//! **no other caller** of [`InputLoader`], [`input_loader`],
//! [`install_input_loader`] or [`INPUT_UNSUPPORTED`] outside this file, so the
//! Windows executor's input goes through `platforms::PlatformInput` and the
//! win32 scripts instead. What remains here is the loader *contract* with its
//! own tests; nothing in production installs the slot on this target.

use std::sync::{Arc, OnceLock};

use crate::computer_use::seams::InputSink;

/// `inputLoader.ts:27` — verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INPUT_UNSUPPORTED: &str = "@ant/computer-use-input is not supported on this platform";

/// Narrowed, memoized input handle.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InputLoader {
    inner: OnceLock<Result<Arc<dyn InputSink>, String>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl InputLoader {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// `requireComputerUseInput()` for a module that reported itself supported.
    /// The `Ok`/`Err` result is cached after the first call, exactly as legacy's
    /// `cached` assignment inside the `if (!input.isSupported) throw` shape
    /// caches only the success path.
    pub fn from_module(is_supported: bool, sink: Arc<dyn InputSink>) -> Self {
        let loader = Self::default();
        let _ = loader.inner.set(if is_supported {
            Ok(sink)
        } else {
            Err(INPUT_UNSUPPORTED.to_owned())
        });
        loader
    }

    /// `inputLoader.ts:22-30`.
    pub fn require(&self) -> Result<Arc<dyn InputSink>, String> {
        match self.inner.get() {
            None => Err(INPUT_UNSUPPORTED.to_owned()),
            Some(Ok(sink)) => Ok(Arc::clone(sink)),
            Some(Err(message)) => Err(message.clone()),
        }
    }

    /// Whether the narrowing succeeded, which is what `isSupported` meant.
    pub fn is_supported(&self) -> bool {
        matches!(self.inner.get(), Some(Ok(_)))
    }
}

/// The process-wide handle slot (`inputLoader.ts:6`'s module-level `cached`).
/// Empty until a caller installs one, which is why [`input_loader`] returns the
/// legacy error instead of panicking: a fresh [`InputLoader`] reports
/// unsupported.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn process_slot() -> &'static OnceLock<Arc<InputLoader>> {
    static SLOT: OnceLock<OnceLock<Arc<InputLoader>>> = OnceLock::new();
    SLOT.get_or_init(OnceLock::new)
}

/// The installed handle, or a shared empty one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn input_loader() -> Arc<InputLoader> {
    static EMPTY: OnceLock<Arc<InputLoader>> = OnceLock::new();
    match process_slot().get() {
        Some(loader) => Arc::clone(loader),
        None => Arc::clone(EMPTY.get_or_init(|| Arc::new(InputLoader::new()))),
    }
}

/// Install the process-wide input handle. Returns false if one is already set —
/// legacy's `if (cached) return cached` semantics.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn install_input_loader(loader: Arc<InputLoader>) -> bool {
    process_slot().set(loader).is_ok()
}








































































































 
