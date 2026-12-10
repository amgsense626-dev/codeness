//! Port of `src/utils/computerUse/executor.ts`.
//!
//! The orchestration layer between the MCP tool dispatcher and the machine.
//! Everything here is *sequencing* —what order to poke the OS in, and what to do
//! when a step fails —which is the part worth porting and the part that is fully
//! testable without touching a desktop.
//!
//! ## The rules this file encodes (each cited at its source line)
//!
//! - **Move, then 50ms, then act** (`:150-157`). Never an animated move on the
//!   click / scroll / drag-from path: the intermediate frames used to trigger
//!   hover states and emit stray `.leftMouseDragged` events.
//! - **Modifiers are bracketed** (`:187-202`) and released in reverse order,
//!   tracking only what actually got pressed, so a mid-press throw cannot leave
//!   the user holding Shift.
//! - **Clipboard typing verifies the write** (`:217-243`): save →write →//!   read-back →if the read-back differs, throw and never press Cmd+V; restore in
//!   a `finally` so a throw never leaves the user's clipboard clobbered.
//! - **The drag button release is unconditional** (`:698-713`): the `finally`
//!   means the user's left button is never left stuck because our move threw.
//! - **Screenshots are pre-sized to the API transcoder budget** (`:459-557`,
//!   [`crate::computer_use::image_resize`]) so server-side resizing never breaks
//!   coordinate coherence.
//! - **The terminal is a surrogate host** (`:381-397`): the emulator we run
//!   inside is exempted from hide and stripped from the capture allow-list,
//!   because a CLI owns no window.
//! - **Native calls go through the drain pump** (`:424`, `:485`, `:522`, `:544`,
//!   `:583`, `:607`, `:622`, `:634`, `:667`, `:775`) and the Escape hole-punch
//!   fires before any bare-Escape post (`:586`, `:613`).
//!
//! ## Seams
//!
//! No method here spawns, captures, clicks or launches. Each goes through
//! [`crate::computer_use::seams`]; tests drive a [`Recorder`] and assert on the
//! resulting call trace.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::computer_use::common::{
    CLI_HOST_BUNDLE_ID, cli_cu_capabilities, get_terminal_bundle_id_from,
};
use crate::computer_use::drain::{DrainEnv, PumpState, drain};
use crate::computer_use::esc_hotkey::EscHotkey;
use crate::computer_use::image_resize::compute_target_dims;
use crate::computer_use::seams::{
    AppIdentity, ButtonAction, Clipboard, ComputerUseHost, DisplayGeometry, FrontmostAppInfo,
    InputSink, InstalledApp, KeyAction, MouseButton, RunningApp, ScreenshotResult, ScrollDirection,
    Sleep, WindowDisplays,
};

/// `executor.ts:57`.
pub const SCREENSHOT_JPEG_QUALITY: f64 = 0.75;
/// `executor.ts:148` — the input→HID→AppKit→NSEvent round-trip.
pub const MOVE_SETTLE_MS: f64 = 50.0;
/// `executor.ts:574`, `:585` —125Hz USB polling cadence between repeats.
pub const KEY_REPEAT_INTERVAL_MS: f64 = 8.0;
/// `executor.ts:233` —battle-tested paste-effect vs clipboard-restore race.
pub const PASTE_SETTLE_MS: f64 = 100.0;
/// `executor.ts:269-276` —2000 px/sec, capped at 0.5s, 60fps, and the
/// sub-3-frame threshold that falls through to an instant move.
pub const ANIMATION_PX_PER_SEC: f64 = 2000.0;
pub const ANIMATION_MAX_SEC: f64 = 0.5;
pub const ANIMATION_FRAME_RATE: f64 = 60.0;
pub const ANIMATION_MIN_SEC: f64 = 0.03;

/// `executor.ts:301-303` on the Windows-only build.
pub fn unsupported_platform_message(platform: &str) -> String {
    format!("createCliExecutor called on {platform}. Computer control requires Windows.")
}

/// `executor.ts:134-138` —a single-element sequence spelling "escape" or "esc",
/// case-insensitive. Enigo accepts both spellings, so the CGEventTap hole-punch
/// has to as well.
pub fn is_bare_escape(parts: &[String]) -> bool {
    if parts.len() != 1 {
        return false;
    }
    let lower = parts[0].to_lowercase();
    lower == "escape" || lower == "esc"
}

/// `executor.ts:571`, `:580` —split a chord on `+`, dropping empty pieces
/// (`.filter(p => p.length > 0)`). No case folding: the native layer owns that.
pub fn parse_key_sequence(sequence: &str) -> Vec<String> {
    sequence
        .split('+')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `JS Math.round` is half-up; Rust's `f64::round` is half-away-from-zero. They
/// differ on negatives, and a multi-monitor layout can have negative coordinates,
/// so the distinction is spelled out rather than assumed away.
pub fn round_half_up(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `executor.ts:533-537`'s `regionLogical`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Region {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Fill the display geometry a cross-platform capture backend did not report.
///
/// The Windows backend returns only the image dimensions; without this fill,
/// `displayWidth`/`displayHeight` stay at their `Default` zeros and
/// `scale_coord` maps every post-screenshot point back to the display origin.
/// A backend that did populate the fields keeps its capture-time values.
fn with_display_geometry(mut shot: ScreenshotResult, display: DisplayGeometry) -> ScreenshotResult {
    let missing_display_geometry = !shot.display_width.is_finite()
        || shot.display_width <= 0.0
        || !shot.display_height.is_finite()
        || shot.display_height <= 0.0;
    if missing_display_geometry {
        shot.display_width = display.width;
        shot.display_height = display.height;
        shot.origin_x = display.origin_x;
        shot.origin_y = display.origin_y;
    }
    if shot.display_id.is_none() {
        shot.display_id = Some(display.display_id);
    }
    shot
}

/// `executor.ts:473-478`'s options object.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ResolvePrepareCaptureOptions {
    pub allowed_bundle_ids: Vec<String>,
    pub preferred_display_id: Option<i64>,
    pub auto_resolve: bool,
    pub do_hide: Option<bool>,
}

/// `ResolvePrepareCaptureResult`.
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ResolvedCapture {
    pub shot: ScreenshotResult,
    pub hidden: Vec<String>,
    pub activated: Option<String>,
    pub display_id: i64,
}

/// Everything the executor reaches outside itself.
pub struct ExecutorEnv {
    /// The native module, already split into its two halves. `ComputerUseHost`
    /// aggregates `ScreenCapture` + `NativeSurface`, and a `dyn` object only
    /// exposes its own principal trait, so the aggregate cannot be called
    /// directly —[`ExecutorEnvBuilder::host`] does the upcast once at build time
    /// so no call site repeats it.
    pub surface: Arc<dyn crate::computer_use::seams::NativeSurface>,
    pub capture: Arc<dyn crate::computer_use::seams::ScreenCapture>,
    pub input: Arc<dyn InputSink>,
    pub clipboard: Arc<dyn Clipboard>,
    pub sleep: Arc<dyn Sleep>,
    pub pump: Arc<PumpState>,
    /// `executor.ts:308` —`const isDarwin = process.platform === 'darwin'`.
    pub is_darwin: bool,
    /// Raw `process.platform`; only the guard message reads it.
    pub platform: String,
    /// `platforms/win32.ts:144`'s `getBoundHwnd()`. A function pointer so it is
    /// scriptable per test and allocation-free on the hot path.
    pub bound_hwnd: fn() -> Option<i64>,
    /// The **already-resolved** terminal bundle id —the value
    /// [`crate::computer_use::common::get_terminal_bundle_id`] would return.
    /// Injected rather than read so the surrogate-host logic is testable without
    /// mutating the process environment.
    pub terminal_bundle_id: Option<String>,
    /// `hostAdapter.ts:44-45` —the sub-gates are consulted **per call**, not
    /// once: legacy passes thunks, so a GrowthBook flip takes effect on the next
    /// action within the same session.
    pub mouse_animation: Arc<dyn Fn() -> bool + Send + Sync>,
    pub hide_before_action: Arc<dyn Fn() -> bool + Send + Sync>,
    pub esc: Arc<EscHotkey>,
    pub log: Arc<dyn Fn(String) + Send + Sync>,
    /// The Win32 Office/OCR surface `create_cli_executor` installs on a Windows
    /// build: Excel, OCR, and Word COM scripts over the same injected [`Shell`]
    /// as the platform back-end. `None` on the fail-closed default env.
    pub office: Option<Arc<crate::computer_use::win32::Win32Office>>,
}

impl Default for ExecutorEnv {
    fn default() -> Self {
        let host = Arc::new(crate::computer_use::seams::host::UnsupportedHost::new());
        Self {
            surface: Arc::clone(&host).as_surface(),
            capture: Arc::clone(&host).as_capture(),
            input: Arc::new(crate::computer_use::seams::UnavailableInput),
            clipboard: Arc::new(crate::computer_use::seams::UnavailableClipboard),
            sleep: Arc::new(crate::computer_use::seams::NoopSleep),
            pump: Arc::new(PumpState::new()),
            is_darwin: false,
            platform: "linux".to_owned(),
            bound_hwnd: || None,
            terminal_bundle_id: None,
            mouse_animation: Arc::new(|| true),
            hide_before_action: Arc::new(|| true),
            esc: Arc::new(EscHotkey::new()),
            log: Arc::new(|_| {}),
            office: None,
        }
    }
}

impl DrainEnv for ExecutorEnv {
    fn is_darwin(&self) -> bool {
        self.is_darwin
    }
    fn pump(&self) -> &PumpState {
        &self.pump
    }
    fn tick(&self) {
        self.surface.drain_main_run_loop();
    }
}

impl ExecutorEnv {
    pub fn builder() -> ExecutorEnvBuilder {
        ExecutorEnvBuilder(Some(ExecutorEnv::default()))
    }
}

/// Fluent builder, so a test states only what it varies.
pub struct ExecutorEnvBuilder(Option<ExecutorEnv>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ExecutorEnvBuilder {
    fn env(&mut self) -> &mut ExecutorEnv {
        self.0.as_mut().expect("builder not consumed")
    }
    /// Install the native module. The aggregate is split into its two halves
    /// here —see the field comment on [`ExecutorEnv::surface`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn host(mut self, host: Arc<dyn ComputerUseHost>) -> Self {
        let env = self.env();
        env.surface = Arc::clone(&host).as_surface();
        env.capture = host.as_capture();
        self
    }
    /// Install only the app/display half (a host with no capture back-end).
    pub fn surface(mut self, surface: Arc<dyn crate::computer_use::seams::NativeSurface>) -> Self {
        self.env().surface = surface;
        self
    }
    /// Install only the screenshot half.
    pub fn capture(mut self, capture: Arc<dyn crate::computer_use::seams::ScreenCapture>) -> Self {
        self.env().capture = capture;
        self
    }
    pub fn input(mut self, input: Arc<dyn InputSink>) -> Self {
        self.env().input = input;
        self
    }
    pub fn clipboard(mut self, clipboard: Arc<dyn Clipboard>) -> Self {
        self.env().clipboard = clipboard;
        self
    }
    pub fn sleep(mut self, sleep: Arc<dyn Sleep>) -> Self {
        self.env().sleep = sleep;
        self
    }
    pub fn pump(mut self, pump: Arc<PumpState>) -> Self {
        self.env().pump = pump;
        self
    }
    /// Takes the raw platform string and derives `is_darwin` from it, so the two
    /// can never disagree.
    pub fn platform(mut self, platform: &str) -> Self {
        self.env().platform = platform.to_owned();
        self.env().is_darwin = platform == "darwin";
        self
    }
    pub fn bound_hwnd(mut self, f: fn() -> Option<i64>) -> Self {
        self.env().bound_hwnd = f;
        self
    }
    pub fn terminal_bundle_id(mut self, id: Option<String>) -> Self {
        self.env().terminal_bundle_id = id;
        self
    }
    pub fn mouse_animation(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.env().mouse_animation = Arc::new(f);
        self
    }
    pub fn hide_before_action(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.env().hide_before_action = Arc::new(f);
        self
    }
    pub fn esc(mut self, esc: Arc<EscHotkey>) -> Self {
        self.env().esc = esc;
        self
    }
    pub fn log(mut self, log: Arc<dyn Fn(String) + Send + Sync>) -> Self {
        self.env().log = log;
        self
    }
    pub fn office(mut self, office: Option<Arc<crate::computer_use::win32::Win32Office>>) -> Self {
        self.env().office = office;
        self
    }
    pub fn build(mut self) -> Arc<ExecutorEnv> {
        Arc::new(self.0.take().expect("builder consumed once"))
    }
}

/// `executor.ts:399-794`'s returned object.
#[derive(Clone)]
pub struct ComputerExecutor {
    env: Arc<ExecutorEnv>,
    /// `executor.ts:381`.
    terminal_bundle_id: Option<String>,
    /// `executor.ts:382`.
    surrogate_host: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ComputerExecutor {
    /// `createCliExecutor` (`executor.ts:296-397`) on the Windows-only
    /// build, including the terminal-detection log line. Any non-Windows
    /// platform string is rejected with the Windows-only message.
    pub fn new(env: Arc<ExecutorEnv>) -> Result<Self, String> {
        if env.platform != "win32" {
            return Err(unsupported_platform_message(&env.platform));
        }
        // The injected value is already a bundle id, so it goes through the same
        // lookup the real path uses (an env-terminal name resolves via the table).
        let terminal_bundle_id = get_terminal_bundle_id_from(
            env.terminal_bundle_id.as_deref(),
            env.terminal_bundle_id.as_deref(),
        );
        let surrogate_host = terminal_bundle_id
            .clone()
            .unwrap_or_else(|| CLI_HOST_BUNDLE_ID.to_owned());
        // `:393-397`.
        (env.log)(match &terminal_bundle_id {
            Some(id) => format!(
                "[computer-use] terminal {id} → surrogate host (hide-exempt, activate-skip, screenshot-excluded)"
            ),
            None => {
                "[computer-use] terminal not detected; falling back to sentinel host".to_owned()
            }
        });
        Ok(Self {
            env,
            terminal_bundle_id,
            surrogate_host,
        })
    }

    /// The injected sleep seam, for handlers that pace their own loop
    /// (`toolCalls.ts`'s 8 ms inter-grapheme sleep).
    pub(crate) fn sleep_ms(&self, ms: u64) {
        self.env.sleep.sleep_ms(ms as f64);
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn surrogate_host(&self) -> &str {
        &self.surrogate_host
    }

    pub fn terminal_bundle_id(&self) -> Option<&str> {
        self.terminal_bundle_id.as_deref()
    }

    /// The Win32 Office/OCR surface installed by `create_cli_executor` —
    /// Excel read/write, OCR region/window, and Word read/write all run over the
    /// same injected [`crate::computer_use::seams::Shell`] as the platform.
    /// `None` only for an env built without the office handle (tests/default).
    pub fn office(&self) -> Option<&crate::computer_use::win32::Win32Office> {
        self.env.office.as_deref()
    }

    /// `executor.ts:400-403` —`capabilities` spreads `CLI_CU_CAPABILITIES` and
    /// adds `hostBundleId`. The bundle id is exposed separately because here it is
    /// a runtime value.
    pub fn capabilities(&self) -> crate::computer_use::common::CliCuCapabilities {
        cli_cu_capabilities(Some(crate::computer_use::common::platform_from_str(
            &self.env.platform,
        )))
    }

    /// `executor.ts:402` —the **sentinel**, deliberately not the terminal: the
    /// package's frontmost gate uses this one, and the terminal being frontmost is
    /// fine.
    pub fn host_bundle_id(&self) -> &'static str {
        CLI_HOST_BUNDLE_ID
    }

    /// `executor.ts:388-391` —strip the terminal from a capture allow-list so it
    /// never photobombs a screenshot. An undetected terminal means a copy,
    /// unchanged.
    pub fn without_terminal(&self, allowed: &[String]) -> Vec<String> {
        match &self.terminal_bundle_id {
            None => allowed.to_vec(),
            Some(term) => allowed.iter().filter(|id| *id != term).cloned().collect(),
        }
    }

    fn surface(&self) -> &Arc<dyn crate::computer_use::seams::NativeSurface> {
        &self.env.surface
    }

    /// The capture half is reached through `env.capture` inside the pumped
    /// closures (the closure owns the `Arc<ExecutorEnv>`), so there is no
    /// `self`-taking accessor for it.
    fn input(&self) -> &Arc<dyn InputSink> {
        &self.env.input
    }

    /// Hold the drain pump for one native call, mapping a timeout to its legacy
    /// message text so every failure on this surface is the same `String`.
    ///
    /// `work` receives its own `Arc<ExecutorEnv>`: [`drain`] needs the env by
    /// reference while the closure needs to own one, so the helper keeps the two
    /// handles apart instead of leaking that plumbing into every call site.
    fn pumped<T, F>(&self, work: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(Arc<ExecutorEnv>) -> Result<T, String> + Send + 'static,
    {
        let pump_env = Arc::clone(&self.env);
        let work_env = Arc::clone(&self.env);
        drain(&pump_env, move || work(work_env)).map_err(|timeout| timeout.message())?
    }

    /// `executor.ts:407-445`.
    ///
    /// `prepareDisplay` is not `@MainActor`, but its `.hide()` calls queue
    /// window-manager events on the CFRunLoop; unpumped they pile up during
    /// Swift's ~1s of usleeps and then flush at once —visible window flashing
    /// (`:414-420`). Worst case is 100ms + 5x200ms of safety net, well under the
    /// 30s pump ceiling.
    pub fn prepare_for_action(
        &self,
        allowlist: &[String],
        display_id: Option<i64>,
    ) -> Result<Vec<String>, String> {
        if !(self.env.hide_before_action)() {
            // `:411-413` —nothing hidden, so nothing to unhide at turn end.
            return Ok(Vec::new());
        }
        let allowlist = allowlist.to_vec();
        let host_bundle = self.surrogate_host.clone();
        // "Continue with action execution even if switching fails" —the frontmost
        // gate in the package catches any actually-unsafe state (`:419-423`).
        self.pumped(move |env| {
            match env
                .surface
                .prepare_display(&allowlist, &host_bundle, display_id)
            {
                Ok(result) => {
                    if !result.activated.is_empty() {
                        // `:431` —the guard is JS truthiness, so "" logs nothing.
                        (env.log)(format!(
                            "[computer-use] prepareForAction: activated {}",
                            result.activated
                        ));
                    }
                    Ok(result.hidden)
                }
                Err(err) => {
                    (env.log)(format!(
                        "[computer-use] prepareForAction failed; continuing to action: {err}"
                    ));
                    Ok(Vec::new())
                }
            }
        })
    }

    /// `executor.ts:447-455` —the surrogate host is **appended**, so the preview
    /// matches what `prepareForAction` will actually hide.
    pub fn preview_hide_set(
        &self,
        allowlist: &[String],
        display_id: Option<i64>,
    ) -> Result<Vec<AppIdentity>, String> {
        let mut with_host = allowlist.to_vec();
        with_host.push(self.surrogate_host.clone());
        self.surface().preview_hide_set(&with_host, display_id)
    }

    /// `executor.ts:459-461`.
    pub fn get_display_size(&self, display_id: Option<i64>) -> Result<DisplayGeometry, String> {
        self.surface().display_size(display_id)
    }

    /// `executor.ts:463-465`.
    pub fn list_displays(&self) -> Result<Vec<DisplayGeometry>, String> {
        self.surface().list_displays()
    }

    /// `executor.ts:467-471`.
    pub fn find_window_displays(
        &self,
        bundle_ids: &[String],
    ) -> Result<Vec<WindowDisplays>, String> {
        self.surface().find_window_displays(bundle_ids)
    }

    /// `executor.ts:473-505`.
    pub fn resolve_prepare_capture(
        &self,
        opts: &ResolvePrepareCaptureOptions,
    ) -> Result<ResolvedCapture, String> {
        let d = self.surface().display_size(opts.preferred_display_id)?;
        let (target_w, target_h) = compute_target_dims(d.width, d.height, d.scale_factor);
        let allowed = self.without_terminal(&opts.allowed_bundle_ids);
        let host_bundle = self.surrogate_host.clone();
        let preferred = opts.preferred_display_id;
        let auto_resolve = opts.auto_resolve;
        let do_hide = opts.do_hide;
        let geometry_display_id = d.display_id;
        let raw = self.pumped(move |env| {
            env.capture.resolve_prepare_capture(
                &allowed,
                &host_bundle,
                SCREENSHOT_JPEG_QUALITY,
                target_w,
                target_h,
                preferred,
                auto_resolve,
                do_hide,
            )
        })?;
        // `:500-504` —fill the fields the cross-platform shape does not carry.
        Ok(ResolvedCapture {
            shot: with_display_geometry(raw.shot, d),
            hidden: raw.hidden,
            activated: raw.activated,
            display_id: preferred.unwrap_or(geometry_display_id),
        })
    }

    /// `executor.ts:512-531`.
    pub fn screenshot(
        &self,
        allowed_bundle_ids: &[String],
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        let d = self.surface().display_size(display_id)?;
        let (target_w, target_h) = compute_target_dims(d.width, d.height, d.scale_factor);
        let allowed = self.without_terminal(allowed_bundle_ids);
        let shot = self.pumped(move |env| {
            env.capture.capture_excluding(
                &allowed,
                SCREENSHOT_JPEG_QUALITY,
                target_w,
                target_h,
                display_id,
            )
        })?;
        Ok(with_display_geometry(shot, d))
    }

    /// `executor.ts:533-557`.
    pub fn zoom(
        &self,
        region: &Region,
        allowed_bundle_ids: &[String],
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        let d = self.surface().display_size(display_id)?;
        // Note the region's own w/h, not the display's (`:539-543`).
        let (out_w, out_h) = compute_target_dims(region.w, region.h, d.scale_factor);
        let allowed = self.without_terminal(allowed_bundle_ids);
        let (x, y, w, h) = (region.x, region.y, region.w, region.h);
        let shot = self.pumped(move |env| {
            env.capture.capture_region(
                &allowed,
                x,
                y,
                w,
                h,
                out_w,
                out_h,
                SCREENSHOT_JPEG_QUALITY,
                display_id,
            )
        })?;
        Ok(with_display_geometry(shot, d))
    }

    /// `executor.ts:568-590` —xdotool-style chord, repeated.
    ///
    /// The non-darwin arm (`:570-578`) calls the platform's `keys()` **outside**
    /// the pump; the darwin arm (`:583-589`) calls it inside. Only the first is
    /// reachable here: the darwin back-end and the Swift dispatch queue were
    /// deleted with the non-Windows targets (round 120), and the win32 back-end
    /// is synchronous.
    pub fn key(&self, sequence: &str, repeat: Option<u32>) -> Result<(), String> {
        let parts = parse_key_sequence(sequence);
        let n = repeat.unwrap_or(1);
        if !self.env.is_darwin {
            for i in 0..n {
                if i > 0 {
                    self.env.sleep.sleep_ms(KEY_REPEAT_INTERVAL_MS);
                }
                self.input().keys(&parts)?;
            }
            return Ok(());
        }
        let esc = Arc::clone(&self.env.esc);
        let is_esc = is_bare_escape(&parts);
        self.pumped(move |env| {
            for i in 0..n {
                if i > 0 {
                    env.sleep.sleep_ms(KEY_REPEAT_INTERVAL_MS);
                }
                if is_esc {
                    esc.notify_expected_escape();
                }
                env.input.keys(&parts)?;
            }
            Ok(())
        })
    }

    /// `executor.ts:592-624`.
    ///
    /// `orphaned` is the timeout-race guard (`:599-603`): if the press-phase drain
    /// times out while the Escape hotkey's pump retain keeps the pump alive, the
    /// orphaned lambda would keep pushing to `pressed` after the `finally` had
    /// already drained it, leaving keys stuck. The flag stops it at the next
    /// iteration.
    pub fn hold_key(&self, key_names: &[String], duration_ms: f64) -> Result<(), String> {
        let pressed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let orphaned = Arc::new(AtomicBool::new(false));
        let esc = Arc::clone(&self.env.esc);
        let names = key_names.to_vec();
        let press_pressed = Arc::clone(&pressed);
        let press_orphaned = Arc::clone(&orphaned);

        let press = self.pumped(move |env| {
            for k in &names {
                if press_orphaned.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if is_bare_escape(std::slice::from_ref(k)) {
                    // A bare Escape held down must not fire the abort.
                    esc.notify_expected_escape();
                }
                env.input.key(k, KeyAction::Press)?;
                // `:617` —the push follows the await, so a failed press never
                // enters `pressed` and is therefore never released.
                press_pressed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(k.clone());
            }
            Ok(())
        });
        // NOTE: no `?` here. The release below is legacy's `finally` and must run
        // whether the press phase succeeded, threw, or timed out.

        // The hold sits *outside* the pump so `durationMs` is not bounded by the
        // 30s ceiling (`:594-596`, `:619`).
        if press.is_ok() {
            self.env.sleep.sleep_ms(duration_ms);
        }

        orphaned.store(true, Ordering::SeqCst);
        let mut list = std::mem::take(&mut *pressed.lock().unwrap_or_else(|p| p.into_inner()));
        let released = self.pumped(move |env| {
            release_pressed(&*env.input, &mut list);
            Ok(())
        });

        match (press, released) {
            (Err(press_err), _) => Err(press_err),
            (Ok(()), Err(release_err)) => Err(release_err),
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    /// `executor.ts:626-638`.
    ///
    /// The non-darwin arm (`:628-630`) is a **platform dispatch, not a flag**:
    /// legacy ignores `viaClipboard` entirely on Windows/Linux and always calls
    /// `platform.input.typeText`. The clipboard route below is the darwin arm
    /// only, which is why the `'ctrl'` spelling there (`:232`) is unreachable in
    /// the shipped source. On this Windows-only build `is_darwin` is false, so
    /// the clipboard route is exercised only by tests that force the flag; the
    /// remaining gap is the win32 backend's bound-HWND `typeText`, which is
    /// still unported (`platforms.rs` documents it as a win32-row gap).
    pub fn type_text(&self, text: &str, via_clipboard: bool) -> Result<(), String> {
        if !self.env.is_darwin {
            // `:628-630` — `platform.input.typeText(text)`, flag ignored.
            return self.input().type_text(text);
        }
        if !via_clipboard {
            // `:637` —the plain keystroke path is not pumped in legacy either.
            return self.input().type_text(text);
        }
        let text = text.to_owned();
        self.pumped(move |env| {
            let saved: Option<String> = match env.clipboard.read() {
                Ok(value) => Some(value),
                Err(_) => {
                    // `:222-225` —proceed without a restore rather than fail the
                    // type outright.
                    (env.log)(
                        "[computer-use] pbpaste before paste failed; proceeding without restore"
                            .to_owned(),
                    );
                    None
                }
            };

            let result = (|| -> Result<(), String> {
                env.clipboard.write(&text)?;
                if env.clipboard.read()? != text {
                    // `:230` —pasting junk is worse than not pasting.
                    return Err("Clipboard write did not round-trip.".to_owned());
                }
                // `:232` —`process.platform === 'darwin' ? 'command' : 'ctrl'`.
                let modifier = if env.is_darwin { "command" } else { "ctrl" };
                env.input.keys(&[modifier.to_owned(), "v".to_owned()])?;
                env.sleep.sleep_ms(PASTE_SETTLE_MS);
                Ok(())
            })();

            // `finally` (`:234-242`) —restore only what was actually saved.
            if let Some(previous) = saved {
                if env.clipboard.write(&previous).is_err() {
                    (env.log)("[computer-use] clipboard restore after paste failed".to_owned());
                }
            }
            result
        })
    }

    /// `executor.ts:640-642`.
    pub fn read_clipboard(&self) -> Result<String, String> {
        self.env.clipboard.read()
    }

    pub fn write_clipboard(&self, text: &str) -> Result<(), String> {
        self.env.clipboard.write(text)
    }

    /// `executor.ts:646-648`.
    pub fn move_mouse(&self, x: f64, y: f64) -> Result<(), String> {
        self.move_and_settle(x, y)
    }

    /// `executor.ts:150-157` —instant move, then the HID round-trip.
    fn move_and_settle(&self, x: f64, y: f64) -> Result<(), String> {
        self.input().move_mouse(x, y, false)?;
        self.env.sleep.sleep_ms(MOVE_SETTLE_MS);
        Ok(())
    }

    /// `executor.ts:657-675`.
    pub fn click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u32,
        modifiers: Option<&[String]>,
    ) -> Result<(), String> {
        self.move_and_settle(x, y)?;
        let mods: Vec<String> = modifiers.unwrap_or(&[]).to_vec();
        if mods.is_empty() {
            // `:673` —the modifier-less path needs no pump: no `key()` inside.
            return self
                .input()
                .mouse_button(button, ButtonAction::Click, count);
        }
        // AppKit derives `NSEvent.clickCount` from timing plus position proximity,
        // so double/triple work without setting the CGEvent clickState field.
        self.pumped(move |env| {
            with_modifiers(&env.input, &mods, &|input| {
                input.mouse_button(button, ButtonAction::Click, count)
            })
        })
    }

    /// `executor.ts:677-679`.
    pub fn mouse_down(&self) -> Result<(), String> {
        self.input()
            .mouse_button(MouseButton::Left, ButtonAction::Press, 1)
    }

    /// `executor.ts:681-683`.
    pub fn mouse_up(&self) -> Result<(), String> {
        self.input()
            .mouse_button(MouseButton::Left, ButtonAction::Release, 1)
    }

    /// `executor.ts:685-687`.
    pub fn get_cursor_position(&self) -> Result<(f64, f64), String> {
        self.input().mouse_location()
    }

    /// `executor.ts:698-713`.
    ///
    /// `from == None` means "drag from the current cursor" (a training-set
    /// `left_click_drag` with `start_coordinate` omitted). The release is in a
    /// `finally`: otherwise the user's left button stays stuck-pressed until they
    /// physically click.
    pub fn drag(&self, from: Option<(f64, f64)>, to: (f64, f64)) -> Result<(), String> {
        if let Some((fx, fy)) = from {
            self.move_and_settle(fx, fy)?;
        }
        self.input()
            .mouse_button(MouseButton::Left, ButtonAction::Press, 1)?;
        // `:707` —enigo's move_mouse reads `NSEvent.pressedMouseButtons` to choose
        // `.leftMouseDragged` over `.mouseMoved`; the synthetic down needs a HID
        // round-trip to appear there.
        self.env.sleep.sleep_ms(MOVE_SETTLE_MS);
        let animate = (self.env.mouse_animation)();
        let moved = self.pumped(move |env| animated_move(&env, to.0, to.1, animate));
        // `finally` —always released.
        let released = self
            .input()
            .mouse_button(MouseButton::Left, ButtonAction::Release, 1);
        moved.and(released)
    }

    /// `executor.ts:719-728` —vertical first: it is the common axis, so a
    /// horizontal failure must not lose the vertical.
    pub fn scroll(&self, x: f64, y: f64, dx: f64, dy: f64) -> Result<(), String> {
        self.move_and_settle(x, y)?;
        if dy != 0.0 {
            self.input().mouse_scroll(dy, ScrollDirection::Vertical)?;
        }
        if dx != 0.0 {
            self.input().mouse_scroll(dx, ScrollDirection::Horizontal)?;
        }
        Ok(())
    }

    /// `executor.ts:732-762`.
    pub fn get_frontmost_app(&self) -> Result<Option<FrontmostAppInfo>, String> {
        if !self.env.is_darwin && (self.env.bound_hwnd)().is_some() {
            // With an HWND bound, operations go through SendMessage and never touch
            // the real foreground, so the frontmost gate passes on any allowed app
            // (`:736-748`).
            let running = self.surface().list_running().unwrap_or_default();
            if let Some(first) = running.first() {
                return Ok(Some(FrontmostAppInfo {
                    bundle_id: first.bundle_id.clone(),
                    app_name: first.display_name.clone(),
                }));
            }
            return Ok(Some(FrontmostAppInfo {
                bundle_id: "cu-bound-window".to_owned(),
                app_name: "Bound Window".to_owned(),
            }));
        }
        if self.env.is_darwin {
            // `:756-760` —an empty bundleId also counts as no app.
            let info = self.input().frontmost_app()?;
            return Ok(info.filter(|i| !i.bundle_id.is_empty()));
        }
        // `:750-754` (platform path) then `:761`'s `return null`.
        let info = self.input().frontmost_app().ok().flatten();
        Ok(info.filter(|i| !i.bundle_id.is_empty()))
    }

    /// `executor.ts:764-769`.
    pub fn app_under_point(&self, x: f64, y: f64) -> Result<Option<AppIdentity>, String> {
        self.surface().app_under_point(x, y)
    }

    /// `executor.ts:771-776` —pumped (`@MainActor`). `iconDataUrl` is left
    /// unpopulated on purpose: the approval dialog fetches it lazily.
    pub fn list_installed_apps(&self) -> Result<Vec<InstalledApp>, String> {
        self.pumped(move |env| env.surface.list_installed())
    }

    /// `executor.ts:778-780` —`?? undefined`.
    pub fn get_app_icon(&self, path: &str) -> Option<String> {
        self.surface().icon_data_url(path)
    }

    /// `executor.ts:782-784` —not pumped: not one of the four `@MainActor`
    /// methods.
    pub fn list_running_apps(&self) -> Result<Vec<RunningApp>, String> {
        self.surface().list_running()
    }

    /// `executor.ts:786-793`.
    pub fn open_app(&self, bundle_id: &str) -> Result<(), String> {
        self.surface().open_app(bundle_id)
    }
}

/// `executor.ts:187-202` —bracket `action` with modifier press/release.
/// `pressed` tracks which presses actually landed, so a mid-press throw only
/// releases what was pressed.
fn with_modifiers<T, F>(
    input: &Arc<dyn InputSink>,
    mods: &[String],
    action: &F,
) -> Result<T, String>
where
    F: Fn(&dyn InputSink) -> Result<T, String>,
{
    let mut pressed: Vec<String> = Vec::new();
    let value = (|| -> Result<T, String> {
        for m in mods {
            input.key(m, KeyAction::Press)?;
            pressed.push(m.clone());
        }
        action(&**input)
    })();
    // `finally` —covers a press-phase throw and an action throw alike.
    release_pressed(&**input, &mut pressed);
    value
}

/// `executor.ts:168-177` —release in reverse (last pressed = first released),
/// draining via `pop()` rather than snapshotting the length so a late push from an
/// orphaned lambda is still released. Errors are swallowed so a failed release
/// never masks the real error.
pub fn release_pressed(input: &dyn InputSink, pressed: &mut Vec<String>) {
    while let Some(key) = pressed.pop() {
        let _ = input.key(&key, KeyAction::Release);
    }
}

/// `executor.ts:254-292` —ease-out-cubic at 60fps, distance-proportional at
/// 2000 px/sec, capped at 0.5s. Off-gate (or under ~2 frames) falls through to
/// `moveAndSettle`. Called only for drag-to, because target apps may watch for
/// `.leftMouseDragged` specifically and the slow motion gives them time to process
/// intermediate positions (scrollbars, window resizes).
fn animated_move(
    env: &Arc<ExecutorEnv>,
    target_x: f64,
    target_y: f64,
    mouse_animation_enabled: bool,
) -> Result<(), String> {
    if !mouse_animation_enabled {
        return move_and_settle(env, target_x, target_y);
    }
    let (start_x, start_y) = env.input.mouse_location()?;
    let delta_x = target_x - start_x;
    let delta_y = target_y - start_y;
    let distance = (delta_x * delta_x + delta_y * delta_y).sqrt();
    if distance < 1.0 {
        // `:266` —nothing to animate, and deliberately no settle either.
        return Ok(());
    }
    let duration_sec = (distance / ANIMATION_PX_PER_SEC).min(ANIMATION_MAX_SEC);
    if duration_sec < ANIMATION_MIN_SEC {
        return move_and_settle(env, target_x, target_y);
    }
    let frame_interval_ms = 1000.0 / ANIMATION_FRAME_RATE;
    let total_frames = (duration_sec * ANIMATION_FRAME_RATE).floor();
    let mut frame = 1.0;
    while frame <= total_frames {
        let t = frame / total_frames;
        let eased = 1.0 - (1.0 - t).powi(3);
        env.input.move_mouse(
            round_half_up(start_x + delta_x * eased),
            round_half_up(start_y + delta_y * eased),
            false,
        )?;
        if frame < total_frames {
            env.sleep.sleep_ms(frame_interval_ms);
        }
        frame += 1.0;
    }
    // `:289-291` —no per-frame sleep after the last frame; this settle is the HID
    // round-trip before the caller's mouseButton reads NSEvent.mouseLocation.
    env.sleep.sleep_ms(MOVE_SETTLE_MS);
    Ok(())
}

fn move_and_settle(env: &Arc<ExecutorEnv>, x: f64, y: f64) -> Result<(), String> {
    env.input.move_mouse(x, y, false)?;
    env.sleep.sleep_ms(MOVE_SETTLE_MS);
    Ok(())
}

/// `executor.ts:802-811` —module-level, not on the executor object, called at
/// turn end outside the executor lifecycle. Fire-and-forget at the call site.
pub fn unhide_computer_use_apps(
    host: &Arc<dyn ComputerUseHost>,
    is_darwin: bool,
    bundle_ids: &[String],
) -> Result<(), String> {
    if bundle_ids.is_empty() {
        return Ok(());
    }
    if is_darwin {
        // `:806-809`.
        return host.unhide(bundle_ids);
    }
    // `:810` —non-darwin is a no-op: `prepareForAction` does not hide apps there.
    Ok(())
}

/// `Platform` (the `CuPlatform` enum) is re-exported by `common`; callers reach it
/// there rather than through this module, since a private re-export is not a
/// public surface.

/// `createCliExecutor` (`executor.ts:296-397`) — the live factory.
///
/// This is the function legacy's `hostAdapter.ts:45` calls to build the CU host
/// adapter, and it is where the platform abstraction becomes the executor: on a
/// Windows build [`crate::computer_use::platforms::load_platform`] selects the
/// `win32` back-end and every native access routes through it. Input is
/// presented through [`PlatformInput`](crate::computer_use::platforms::PlatformInput)
/// (`executor.ts:361-379`) and the app/display/screenshot half through
/// [`PlatformHost`](crate::computer_use::platforms::PlatformHost)
/// (`executor.ts:317-355`).
///
/// Nothing here spawns a process: the [`crate::computer_use::seams::Shell`] the
/// platform and clipboard use is injected. A test drives a
/// [`Recorder`](crate::computer_use::seams::Recorder) and asserts the PowerShell
/// scripts that *would* run; the real binary installs
/// [`crate::computer_use::seams::system::ExecShell`].
pub fn create_cli_executor(
    platform_name: &str,
    shell: Arc<dyn crate::computer_use::seams::Shell>,
) -> Result<ComputerExecutor, String> {
    // `executor.ts:301-303`.
    if !matches!(platform_name, "darwin" | "win32" | "linux") {
        return Err(format!(
            "createCliExecutor called on {platform_name}. Computer control requires macOS, Windows, or Linux."
        ));
    }
    // `executor.ts:308-310` — the platform abstraction (non-darwin arm).
    let platform = Arc::new(crate::computer_use::platforms::load_platform(
        platform_name,
        Arc::clone(&shell),
    )?);
    let host = Arc::new(crate::computer_use::platforms::PlatformHost::new(
        Arc::clone(&platform),
    ));
    let input = Arc::new(crate::computer_use::platforms::PlatformInput::new(
        Arc::clone(&platform),
    ));
    let clipboard = Arc::new(crate::computer_use::seams::system::CommandClipboard::new(
        Arc::clone(&shell),
        platform_name,
    ));

    // `hostAdapter.ts:46-47` — the two GrowthBook sub-gate getters, read through
    // the frozen config. `fn` pointers (Copy) so both closures can hold one.
    let sub_gates: fn() -> crate::computer_use::gates::CuSubGates =
        crate::computer_use::gates::get_chicago_sub_gates;
    let log: Arc<dyn Fn(String) + Send + Sync> =
        Arc::new(|message: String| crate::computer_use::log_debug(&message));

    let env = ExecutorEnv::builder()
        .surface(Arc::clone(&host) as Arc<dyn crate::computer_use::seams::NativeSurface>)
        .capture(host as Arc<dyn crate::computer_use::seams::ScreenCapture>)
        .input(input)
        .clipboard(clipboard)
        .sleep(Arc::new(crate::computer_use::seams::RealSleep))
        .platform(platform_name)
        .bound_hwnd(crate::computer_use::win32::get_bound_hwnd)
        .office(Some(Arc::new(
            crate::computer_use::win32::Win32Office::new(Arc::clone(&shell)),
        )))
        .terminal_bundle_id(crate::computer_use::common::get_terminal_bundle_id())
        .mouse_animation(move || sub_gates().mouse_animation)
        .hide_before_action(move || sub_gates().hide_before_action)
        .log(log)
        .build();
    ComputerExecutor::new(env)
}













































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
