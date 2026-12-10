//! Hot reload for `<config_dir>/keybindings.json` — the port of legacy's
//! chokidar watcher (`src/keybindings/loadUserBindings.ts:353-450`).
//!
//! ## The gap this closes
//!
//! `InteractiveState::open` reads the file once (`rust/tty.rs:5136`) and nothing
//! re-read it, so a user editing `keybindings.json` mid-session saw no change
//! until restart. Legacy installs
//! `initializeKeybindingWatcher` and reloads on every `add`/`change`/`unlink`.
//!
//! ## What legacy does, and where
//!
//! * Watches the FILE (`chokidar.watch(userPath, …)`, `:386`). `watchDir` is
//!   computed at `:378` only for the pre-check: if the parent is not a
//!   directory, the watcher is never installed and `initialized` is never set
//!   (`:367-378`, `:380`) — so the refusal is permanent for the process.
//! * Refuses outright when customization is gated off (`:357-362`).
//! * Debounces with `awaitWriteFinish: { stabilityThreshold: 500,
//!   pollInterval: 200 }` (`:51`, `:56`, `:389-392`) and `atomic: true`
//!   (`:396`), which coalesces a rename-over into one `change`. `ignoreInitial:
//!   true` (`:388`) means the file as it stands at startup is NOT an event.
//! * `add` and `change` are the same handler (`:398-399`); `unlink` is
//!   `handleDelete` (`:400`).
//! * `handleChange` (`:424-436`) assigns whatever `loadKeybindings()` returned.
//!   For an invalid file that result is `{ defaults, [parse_error] }`
//!   (`:145-199`), so **an invalid edit resolves to the built-in defaults plus a
//!   loud error — the stale custom set is deliberately not kept.** The defaults
//!   are recomputed from code, so the CLI stays usable; only the user's rows go
//!   until the file is fixed.
//! * `handleDelete` (`:439-448`) resets to defaults with no warnings — which is
//!   the same state `loadKeybindings` produces for a missing file (`:174-177`).
//!
//! ## Why this module is shaped the way it is
//!
//! The timing-dependent half is one small struct
//! ([`Watcher::advance`] / [`Watcher::poll`]) and everything the reload
//! *decides* is a pure function ([`reload`], [`warning_notice`]). That is what
//! makes the interesting questions — parse error vs delete, warning text,
//! stability window — testable without a clock.
//!
//! ## No new dependency
//!
//! `Cargo.toml` carries no notify/inotify/watch crate. The TUI loop already
//! polls every 200 ms (`rust/tty.rs:11145`) and already polls a directory on a
//! timer for the `ctrl+T` panels (`PANEL_POLL_INTERVAL`, `rust/tty.rs:11036`),
//! and 200 ms is exactly the cadence legacy's own `awaitWriteFinish` polls at.
//! A second thread plus a platform event backend would add a failure surface
//! beside a loop that already exists, to learn about a single small file.
//!
//! Cost: one `metadata()` per [`FILE_STABILITY_POLL_INTERVAL`] while the TUI is
//! open. Granularity: the signature is `(len, mtime)`. A same-length edit
//! (`ctrl+o` → `ctrl+p`) is still seen because NTFS reports mtime at 100 ns; only
//! a rewrite preserving **both** size and mtime is invisible. Hashing the file
//! would close that at five reads a second, which is a worse trade for a config
//! file this size.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::keybindings::{
    self, DisplayPlatform, KeybindingWarning, KeybindingWarningType, LoadedKeybindings, Severity,
};

/// `FILE_STABILITY_THRESHOLD_MS` (`loadUserBindings.ts:51`): how long a change
/// must hold still before it counts.
pub const FILE_STABILITY_THRESHOLD: Duration = Duration::from_millis(500);

/// `FILE_STABILITY_POLL_INTERVAL_MS` (`loadUserBindings.ts:56`): how often the
/// file is re-`stat`ed. Also the floor between two `poll` calls.
pub const FILE_STABILITY_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// What a `stat` saw. `Unreadable` is its own arm rather than a synonym for
/// `Missing`: chokidar is configured `ignorePermissionErrors: true`
/// (`loadUserBindings.ts:395`), so a file we cannot examine must leave the
/// bindings alone, not look like a deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    Present(FileSignature),
    Missing,
    Unreadable,
}

/// The cheap identity of a file version: its length and modification time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileSignature {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

/// A settled change, after the stability window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchEvent {
    /// A create or a modify — legacy routes both to `handleChange`
    /// (`loadUserBindings.ts:398-399`).
    Changed,
    /// An unlink — `handleDelete` (`loadUserBindings.ts:400`, `:439-448`).
    Deleted,
}

/// The file as it stands right now, in the shape [`reload`] wants.
///
/// `Ok(None)` is "the file is not there" (legacy's `isENOENT` arm), `Err` is
/// "it is there but could not be read" — the two arms legacy keeps apart at
/// `loadUserBindings.ts:174-177` and `:179-191`.
pub type FileRead = Result<Option<String>, String>;

/// Reload the binding table from a file read. Pure: no clock, no filesystem.
///
/// The **current** bindings are not an input, and that is the legacy behaviour
/// rather than an omission. `loadKeybindings` always recomputes
/// `[...defaults, ...userParsed]` from scratch (`loadUserBindings.ts:161-170`),
/// and `handleChange` stores that result wholesale (`:426-430`). Feeding the old
/// table in could only add a keep-stale arm legacy does not have, and that arm's
/// failure mode — a table that is silently one edit out of date — is worse than
/// the visible `parse_error` it would replace.
pub fn reload(read: FileRead, enabled: bool, platform: DisplayPlatform) -> LoadedKeybindings {
    match read {
        // Present: exactly the file path `loadKeybindings` takes, including the
        // parse-error and wrong-shape arms.
        Ok(contents) => keybindings::load_keybindings(contents.as_deref(), enabled, platform),
        // Read failure that is not "missing". Legacy returns the defaults plus
        // `Failed to parse keybindings.json: <reason>` (`:179-191`). Gated like
        // every other arm: an external user never sees user-file warnings.
        Err(reason) => {
            if !enabled {
                return keybindings::load_keybindings(None, false, platform);
            }
            LoadedKeybindings {
                bindings: keybindings::default_bindings(),
                user_bindings: Vec::new(),
                warnings: vec![KeybindingWarning::new(
                    KeybindingWarningType::ParseError,
                    Severity::Error,
                    format!("Failed to parse keybindings.json: {reason}"),
                )],
            }
        }
    }
}

/// The one-line notification legacy raises for a warning list
/// (`useKeybindingWarnings`, `src/keybindings/KeybindingProviderSetup.tsx:59-110`).
///
/// `None` is legacy's `removeNotification('keybinding-config-warning')`: with no
/// warnings the row is *cleared*, not left standing. The caller needs that
/// distinction, which is why this returns an `Option` and not an empty string.
///
/// Colouring (`error` if any error, else `warning`) and legacy's 60 s timeout
/// are properties of its notification queue; this port has no queue, so the
/// notice is published into the status row (see
/// [`super::InteractiveState::apply_keybindings_reload`]).
pub fn warning_notice(warnings: &[KeybindingWarning]) -> Option<String> {
    if warnings.is_empty() {
        return None;
    }
    let errors = warnings
        .iter()
        .filter(|warning| warning.severity == Severity::Error)
        .count();
    let others = warnings
        .iter()
        .filter(|warning| warning.severity == Severity::Warning)
        .count();
    // `plural` from `src/utils/stringUtils.ts:32-38` is `n === 1 ? word : word +
    // 's'`, and the three arms are the ones `useKeybindingWarnings` composes.
    let plural = |count: usize, word: &str| -> String {
        if count == 1 {
            word.to_owned()
        } else {
            format!("{word}s")
        }
    };
    let message = match (errors, others) {
        (0, 0) => return None,
        (0, warnings) => format!(
            "Found {warnings} keybinding {}",
            plural(warnings, "warning")
        ),
        (errors, 0) => format!("Found {errors} keybinding {}", plural(errors, "error")),
        (errors, warnings) => format!(
            "Found {errors} keybinding {} and {warnings} {}",
            plural(errors, "error"),
            plural(warnings, "warning")
        ),
    };
    Some(format!("{message} \u{b7} /doctor for details"))
}

/// The file watcher: one `stat` per [`FILE_STABILITY_POLL_INTERVAL`], a
/// stability window of [`FILE_STABILITY_THRESHOLD`], and nothing else.
///
/// Held by [`super::run_tui`] beside the panels' poll timer, because it is the
/// same kind of thing: a piece of external state the frame depends on that the
/// keyboard will never tell us about.
#[derive(Debug)]
pub struct Watcher {
    path: Option<PathBuf>,
    /// The version currently *in force* — what the loaded table was built from.
    /// `ignoreInitial: true` is this field: the first observation becomes the
    /// baseline and raises no event.
    baseline: Option<Observation>,
    /// A change seen but not yet stable: the value it settled on, and when we
    /// first saw that value.
    pending: Option<(Observation, Instant)>,
    last_poll: Option<Instant>,
}

impl Watcher {
    /// Start watching `path`.
    ///
    /// Disabled in the three cases legacy refuses in, and for the same reason
    /// each is permanent for the process: customization gated off
    /// (`loadUserBindings.ts:357-362`), no resolvable path, or a parent that is
    /// not a directory (`:367-378` — `initialized` is set only after that check
    /// passes, so the refusal is never retried).
    pub fn start(enabled: bool, path: Option<PathBuf>) -> Self {
        let path = match (enabled, path) {
            (true, Some(path)) => {
                let parent_ok = path.parent().map(|parent| parent.is_dir()).unwrap_or(false);
                if parent_ok { Some(path) } else { None }
            }
            _ => None,
        };
        Self {
            path,
            baseline: None,
            pending: None,
            last_poll: None,
        }
    }

    




     

    


     

    



     

    /// The stability machine, with the clock and the filesystem taken out.
    ///
    /// Models chokidar's `awaitWriteFinish`: a change starts a window; the
    /// window restarts at any *new* value; the event fires once the observed
    /// value has held for [`FILE_STABILITY_THRESHOLD`]. Returning to the value
    /// already in force cancels the pending event, because a file that ends up
    /// byte-identical to what is loaded has nothing to reload.
    pub fn advance(&mut self, observed: Observation, now: Instant) -> Option<WatchEvent> {
        // A file we cannot examine tells us nothing (chokidar's
        // `ignorePermissionErrors: true`). Leave the window where it is.
        if observed == Observation::Unreadable {
            return None;
        }
        // `ignoreInitial: true`: the first thing we see is the baseline.
        let Some(baseline) = self.baseline else {
            self.baseline = Some(observed);
            return None;
        };
        // Back to what is already loaded: nothing to do, and any pending change
        // is abandoned.
        if observed == baseline {
            self.pending = None;
            return None;
        }
        match &mut self.pending {
            Some((target, since)) if *target == observed => {
                if now.saturating_duration_since(*since) < FILE_STABILITY_THRESHOLD {
                    return None;
                }
                self.pending = None;
                self.baseline = Some(observed);
                Some(match observed {
                    Observation::Missing => WatchEvent::Deleted,
                    _ => WatchEvent::Changed,
                })
            }
            // A different value arrived inside the window: restart it here.
            Some(pending) => {
                pending.0 = observed;
                pending.1 = now;
                None
            }
            None => {
                self.pending = Some((observed, now));
                None
            }
        }
    }

    /// The only I/O in this module: one `stat`, throttled to
    /// [`FILE_STABILITY_POLL_INTERVAL`], then [`Self::advance`].
    pub fn poll(&mut self, now: Instant) -> Option<WatchEvent> {
        let path = self.path.clone()?;
        if self
            .last_poll
            .is_some_and(|at| now.saturating_duration_since(at) < FILE_STABILITY_POLL_INTERVAL)
        {
            return None;
        }
        self.last_poll = Some(now);
        self.advance(observe(&path), now)
    }

    /// Read the file for a settled event. Not pure (it touches the disk), and
    /// deliberately trivial: every decision it feeds is in [`reload`].
    pub fn read(&self) -> FileRead {
        let Some(path) = self.path.as_deref() else {
            return Ok(None);
        };
        match std::fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            // Deleted between the event and the read: legacy's `isENOENT` arm.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// `stat` the file into an [`Observation`].
fn observe(path: &Path) -> Observation {
    match std::fs::metadata(path) {
        Ok(metadata) => Observation::Present(FileSignature {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Observation::Missing,
        Err(_) => Observation::Unreadable,
    }
}





















































































































































































































































































































































































































































 
