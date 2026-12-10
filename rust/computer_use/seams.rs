//! The desktop-safety contract for this subsystem.
//!
//! Legacy reaches the machine through two native NAPI modules
//! (`@ant/computer-use-input`, `@ant/computer-use-swift`), `pbcopy`/`pbpaste`/
//! `xclip`/PowerShell clipboard cmdlets, and — on Windows — generated
//! PowerShell that calls `SendInput`, `SetCursorPos`, `PrintWindow` and
//! `DwmSetWindowAttribute`. Every one of those is a real side effect on the
//! operator's desktop: moving the cursor, stealing focus, capturing the screen,
//! launching an app, or driving Word/Excel over COM.
//!
//! So: **no code in this crate may invoke any of them from a build, test, or
//! verification run.** Each capability below is a trait; the tests inject a
//! recorder and assert *which* call would be made with *which* arguments. The
//! traits are the same seam the darwin native modules and the Windows PowerShell
//! back-ends would sit behind if they were linked into this binary.
//!
//! ## What is reachable in this build, honestly
//!
//! - [`InputSink`], [`ComputerUseHost`] (via [`host::UnsupportedHost`]),
//!   [`Clipboard`] and [`Shell`] all have a **recording fake** (used by every
//!   test) and a **fail-closed production default** ([`host::UnsupportedHost`],
//!   [`system::CommandClipboard`], [`system::ExecShell`]). The fail-closed types
//!   are real code that returns an error; they are never executed by a test.
//! - The pure logic above the seams — the executor's ordering rules, the drag
//!   animation maths, the clipboard round-trip guard, the lock state machine, the
//!   gate merge, the app-name filter, every PowerShell script body — **is**
//!   exercised, against the recorder. That is where the behaviour lives.
//! - What is *not* delivered anywhere in this lane: a working screenshot, a
//!   working click, a working keystroke. Those need a native module this crate
//!   does not link. This is reported as a limitation in the lane's `GAPS`, not
//!   as a completed capability.

use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Small value types shared by the input and host traits
// ---------------------------------------------------------------------------

/// `input.key(name, 'press' | 'release')` (`inputLoader.ts:15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    Press,
    Release,
}

impl KeyAction {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::Release => "release",
        }
    }
}

/// `input.mouseButton('left' | 'right' | 'middle', ...)`
/// (`executor.ts:669-673`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// `input.mouseButton(_, 'click' | 'press' | 'release', count)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonAction {
    Click,
    Press,
    Release,
}

impl ButtonAction {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::Press => "press",
            Self::Release => "release",
        }
    }
}

/// `input.mouseScroll(amount, 'vertical' | 'horizontal')`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollDirection {
    Vertical,
    Horizontal,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ScrollDirection {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vertical => "vertical",
            Self::Horizontal => "horizontal",
        }
    }

    /// `platforms/types.ts:66` direction spelling used by the cross-platform
    /// back-ends.
    pub fn axis(self) -> &'static str {
        self.as_str()
    }
}

/// `input.getFrontmostAppInfo()` (`executor.ts:757-759`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontmostAppInfo {
    pub bundle_id: String,
    pub app_name: String,
}

/// `DisplayGeometry` (`packages/@ant/computer-use-mcp/src/executor.ts:1-8`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DisplayGeometry {
    pub display_id: i64,
    pub width: f64,
    pub height: f64,
    pub scale_factor: f64,
    pub origin_x: f64,
    pub origin_y: f64,
}

/// `ScreenshotResult` (`.../executor.ts:10-18`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenshotResult {
    pub base64: String,
    pub width: f64,
    pub height: f64,
    pub display_width: f64,
    pub display_height: f64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub display_id: Option<i64>,
}

/// `ResolvePrepareCaptureResult` (`.../executor.ts:39-43`).
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ResolvePrepareCaptureResult {
    pub shot: ScreenshotResult,
    pub hidden: Vec<String>,
    pub activated: Option<String>,
    pub display_id: i64,
}

/// `InstalledApp` (`.../executor.ts:26-31`), `iconDataUrl` left unpopulated
/// exactly as `executor.ts:771-776` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledApp {
    pub bundle_id: String,
    pub display_name: String,
    pub path: String,
}

/// `RunningApp` (`.../executor.ts:33-37`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningApp {
    pub bundle_id: String,
    pub display_name: String,
    pub pid: Option<i64>,
}

/// The result of Swift's `apps.prepareDisplay` (`executor.ts:426-436`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PrepareDisplayResult {
    pub activated: String,
    pub hidden: Vec<String>,
}

/// One `{bundleId, displayName}` pair from `previewHideSet` / `appUnderPoint`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppIdentity {
    pub bundle_id: String,
    pub display_name: String,
}

/// `apps.findWindowDisplays` entry (`executor.ts:467-471`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct WindowDisplays {
    pub bundle_id: String,
    pub display_ids: Vec<i64>,
}

// ---------------------------------------------------------------------------
// InputSink
// ---------------------------------------------------------------------------

/// Keyboard and mouse injection. Every method is a real desktop side effect.
pub trait InputSink: Send + Sync {
    /// `input.moveMouse(x, y, animated)` — `executor.ts:155`, `:280`.
    fn move_mouse(&self, x: f64, y: f64, animated: bool) -> Result<(), String>;
    /// `input.key(name, action)` — `executor.ts:172`, `:195`, `:615`.
    fn key(&self, name: &str, action: KeyAction) -> Result<(), String>;
    /// `input.keys(parts)` — the chord path, `executor.ts:232`, `:587`.
    fn keys(&self, parts: &[String]) -> Result<(), String>;
    /// `input.mouseLocation()` — `executor.ts:264`, `:686`.
    fn mouse_location(&self) -> Result<(f64, f64), String>;
    /// `input.mouseButton(button, action, count)` — `executor.ts:669-682`, `:706-711`.
    fn mouse_button(
        &self,
        button: MouseButton,
        action: ButtonAction,
        click_count: u32,
    ) -> Result<(), String>;
    /// `input.mouseScroll(amount, direction)` — `executor.ts:723-726`.
    fn mouse_scroll(&self, amount: f64, direction: ScrollDirection) -> Result<(), String>;
    /// `input.typeText(text)` — `executor.ts:637`.
    fn type_text(&self, text: &str) -> Result<(), String>;
    /// `input.getFrontmostAppInfo()` — `executor.ts:757`.
    fn frontmost_app(&self) -> Result<Option<FrontmostAppInfo>, String>;
}

/// A [`InputSink`] that refuses everything, for a host with no native module
/// linked. Errors rather than doing nothing, so a missing back-end can never be
/// mistaken for a successful action.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableInput;

impl InputSink for UnavailableInput {
    fn move_mouse(&self, _x: f64, _y: f64, _animated: bool) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn key(&self, _name: &str, _action: KeyAction) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn keys(&self, _parts: &[String]) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn mouse_location(&self) -> Result<(f64, f64), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn mouse_button(
        &self,
        _button: MouseButton,
        _action: ButtonAction,
        _click_count: u32,
    ) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn mouse_scroll(&self, _amount: f64, _direction: ScrollDirection) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn type_text(&self, _text: &str) -> Result<(), String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
    fn frontmost_app(&self) -> Result<Option<FrontmostAppInfo>, String> {
        Err(INPUT_UNAVAILABLE.to_owned())
    }
}

/// `inputLoader.ts:27`'s message, reused for "no input back-end is linked".
pub const INPUT_UNAVAILABLE: &str = "@ant/computer-use-input is not supported on this platform";

/// A [`Clipboard`] that refuses both directions, for a build with no clipboard
/// back-end. Fails rather than returning an empty string, so a caller can never
/// read "nothing was there" where the truth is "we could not look".
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableClipboard;

/// `executor.ts:76`, `:85`, `:93`'s shape off a linked back-end.
pub const CLIPBOARD_UNAVAILABLE: &str = "no clipboard back-end is available";

impl Clipboard for UnavailableClipboard {
    fn read(&self) -> Result<String, String> {
        Err(CLIPBOARD_UNAVAILABLE.to_owned())
    }
    fn write(&self, _text: &str) -> Result<(), String> {
        Err(CLIPBOARD_UNAVAILABLE.to_owned())
    }
}

/// A [`Sleep`] that records nothing and waits nothing — the default for a host
/// with no timer. Real timing is injected where it matters.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSleep;

impl Sleep for NoopSleep {
    fn sleep_ms(&self, _ms: f64) {}
}

// ---------------------------------------------------------------------------
// ScreenCapture / host
// ---------------------------------------------------------------------------

/// Screenshot capture. The most invasive read in the subsystem: it captures the
/// operator's actual screen contents.
pub trait ScreenCapture: Send + Sync {
    /// `screenshot.captureExcluding(allowed, quality, targetW, targetH, displayId)`
    /// — `executor.ts:522-530`.
    fn capture_excluding(
        &self,
        allowed_bundle_ids: &[String],
        jpeg_quality: f64,
        target_width: f64,
        target_height: f64,
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String>;

    /// `screenshot.captureRegion(allowed, x, y, w, h, outW, outH, quality, displayId)`
    /// — `executor.ts:544-556`.
    fn capture_region(
        &self,
        allowed_bundle_ids: &[String],
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        out_width: f64,
        out_height: f64,
        jpeg_quality: f64,
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String>;

    /// `resolvePrepareCapture(allowed, host, quality, targetW, targetH, displayId,
    /// autoResolve, doHide)` — `executor.ts:485-496`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn resolve_prepare_capture(
        &self,
        allowed_bundle_ids: &[String],
        host_bundle_id: &str,
        jpeg_quality: f64,
        target_width: f64,
        target_height: f64,
        display_id: Option<i64>,
        auto_resolve: bool,
        do_hide: Option<bool>,
    ) -> Result<ResolvePrepareCaptureResult, String>;
}

/// The rest of the Swift module's surface: display info, app management, TCC,
/// the run-loop pump, and the Escape hotkey.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait NativeSurface: Send + Sync {
    /// `drainRunLoop.ts:21` — `_drainMainRunLoop()`, i.e. `RunLoop.main.run`.
    fn drain_main_run_loop(&self);

    /// `display.getSize(displayId)` — `executor.ts:460`, `:479`, `:516`, `:538`.
    fn display_size(&self, display_id: Option<i64>) -> Result<DisplayGeometry, String>;
    /// `display.listAll()` — `executor.ts:464`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, String>;

    /// `apps.prepareDisplay(allowed, host, displayId)` — `executor.ts:426-430`.
    fn prepare_display(
        &self,
        allowlist: &[String],
        host_bundle_id: &str,
        display_id: Option<i64>,
    ) -> Result<PrepareDisplayResult, String>;
    /// `apps.previewHideSet(allowed, displayId)` — `executor.ts:451-454`.
    fn preview_hide_set(
        &self,
        allowlist: &[String],
        display_id: Option<i64>,
    ) -> Result<Vec<AppIdentity>, String>;
    /// `apps.findWindowDisplays(bundleIds)` — `executor.ts:470`.
    fn find_window_displays(&self, bundle_ids: &[String]) -> Result<Vec<WindowDisplays>, String>;
    /// `apps.appUnderPoint(x, y)` — `executor.ts:768`.
    fn app_under_point(&self, x: f64, y: f64) -> Result<Option<AppIdentity>, String>;
    /// `apps.listInstalled()` — `executor.ts:775`.
    fn list_installed(&self) -> Result<Vec<InstalledApp>, String>;
    /// `apps.iconDataUrl(path)` — `executor.ts:779`. `None` models the `?? undefined`.
    fn icon_data_url(&self, path: &str) -> Option<String>;
    /// `apps.listRunning()` — `executor.ts:783`.
    fn list_running(&self) -> Result<Vec<RunningApp>, String>;
    /// `apps.open(bundleId)` — `executor.ts:792`. Launching an app is a desktop
    /// side effect, so this is a trait method and nothing else.
    fn open_app(&self, bundle_id: &str) -> Result<(), String>;
    /// `apps.unhide(bundleIds)` — `executor.ts:808`.
    fn unhide(&self, bundle_ids: &[String]) -> Result<(), String>;

    /// `tcc.checkAccessibility()` / `tcc.checkScreenRecording()` —
    /// `hostAdapter.ts:48-53`.
    fn check_accessibility(&self) -> bool;
    fn check_screen_recording(&self) -> bool;

    /// `hotkey.registerEscape(cb)` — `escHotkey.ts:29`. The return value is the
    /// success flag; a `false` models `CGEvent.tapCreate` failing (typically a
    /// missing Accessibility grant).
    fn register_escape(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> bool;
    /// `hotkey.unregister()` — `escHotkey.ts:44`.
    fn unregister_hotkey(&self) -> Result<(), String>;
    /// `hotkey.notifyExpectedEscape()` — `escHotkey.ts:54`.
    fn notify_expected_escape(&self);
}

/// The whole native surface — the shape of one NAPI module, which is what
/// [`crate::computer_use::host_adapter`] caches.
///
/// `NativeSurface` and `ScreenCapture` are kept apart so a caller that only
/// screenshots does not depend on the hotkey API. But a `dyn ComputerUseHost`
/// object cannot reach its supertraits' methods (trait objects implement only
/// their principal trait), so the two upcasts below are required, not
/// conveniences: every implementor says how to hand back its halves.
pub trait ComputerUseHost: ScreenCapture + NativeSurface {
    fn as_surface(self: Arc<Self>) -> Arc<dyn NativeSurface>;
    fn as_capture(self: Arc<Self>) -> Arc<dyn ScreenCapture>;
}

impl<T> ComputerUseHost for T
where
    T: ScreenCapture + NativeSurface + Send + Sync + 'static,
{
    fn as_surface(self: Arc<Self>) -> Arc<dyn NativeSurface> {
        self
    }
    fn as_capture(self: Arc<Self>) -> Arc<dyn ScreenCapture> {
        self
    }
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// `readClipboardViaPbpaste` / `writeClipboardViaPbcopy` (`executor.ts:70-125`).
/// Reading the clipboard is a privacy-relevant read; writing it can clobber what
/// the user copied, which is why `typeViaClipboard` round-trips and restores.
pub trait Clipboard: Send + Sync {
    /// `pbpaste` / `xclip -selection clipboard -o` / `Get-Clipboard`.
    fn read(&self) -> Result<String, String>;
    /// `pbcopy` / `xclip -selection clipboard` / `Set-Clipboard`.
    fn write(&self, text: &str) -> Result<(), String>;
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

/// An `execFileNoThrow`-shaped result (`executor.ts:72` destructures
/// `{stdout, code}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ExecOutput {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            code: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }
    pub fn failed(code: i32) -> Self {
        Self {
            code,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// Everything this subsystem would run as a child process: the clipboard
/// helpers, and the Windows back-end's `powershell -NoProfile -NonInteractive
/// -Command <script>`.
///
/// The Windows scripts are *built* by pure functions in
/// [`crate::computer_use::win32`] and the tests assert on the built text; only a
/// caller outside a test ever hands one to this trait.
pub trait Shell: Send + Sync {
    /// `execFileNoThrow(command, args, opts)`. `input` is stdin (`xclip` and
    /// `pbcopy` write the clipboard through it).
    fn run(&self, command: &str, args: &[String], input: Option<&str>) -> ExecOutput;
}

// ---------------------------------------------------------------------------
// Sleep
// ---------------------------------------------------------------------------

/// `sleep(ms)` (`executor.ts:156`, `:233`, `:291`, `:574`, `:619`, `:707`).
/// The settle timings are behaviour (they are what keep the HID round-trip
/// coherent), so the recorder must see them without a test waiting.
pub trait Sleep: Send + Sync {
    fn sleep_ms(&self, ms: f64);
}

/// A [`Sleep`] that actually waits. Production only; no test uses it except the
/// one that proves the type is callable.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSleep;

impl Sleep for RealSleep {
    fn sleep_ms(&self, ms: f64) {
        if ms > 0.0 {
            std::thread::sleep(std::time::Duration::from_micros((ms * 1000.0) as u64));
        }
    }
}

/// `Date.now()` + `process.pid`, injectable for the same reason as the rest.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
    fn pid(&self) -> i64 {
        std::process::id() as i64
    }
    /// The legacy terminal-emulator name (`env.terminal`).
    fn terminal(&self) -> Option<String> {
        crate::commands::detect_terminal()
    }
    /// `process.env.__CFBundleIdentifier`.
    fn cf_bundle_identifier(&self) -> Option<String> {
        std::env::var("__CFBundleIdentifier").ok()
    }
    /// `process.platform`.
    fn platform(&self) -> String {
        std::env::consts::OS.to_owned()
    }
}

#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        crate::computer_use::now_ms()
    }
}

// ---------------------------------------------------------------------------
// The recorder used by every test in this lane
// ---------------------------------------------------------------------------

/// One recorded call: the legacy-visible name plus its arguments rendered to
/// text, so an assertion reads like the call chain it describes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Call {
    pub name: String,
    pub args: Vec<String>,
    /// A fake's own annotation, rendered **after** the closing paren.
    ///
    /// It exists because a recording fake sometimes needs to label which call
    /// this was (e.g. the Nth clipboard read) without inventing an argument the
    /// real host method does not take: `clipboard.read()` genuinely has zero
    /// arguments, so `clipboard.read(0)` would assert something false about the
    /// Swift/shell surface. `clipboard.read()0` keeps the call faithful and puts
    /// the bookkeeping where it belongs — outside the argument list.
    pub note: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Call {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(name: &str, args: Vec<String>) -> Self {
        Self {
            name: name.to_owned(),
            args,
            note: String::new(),
        }
    }
    /// As [`Call::new`], with a trailing annotation — see [`Call::note`].
    pub fn noted(name: &str, args: Vec<String>, note: &str) -> Self {
        Self {
            name: name.to_owned(),
            args,
            note: note.to_owned(),
        }
    }
    /// `"moveMouse(12, 34, false)"` — the form the assertions compare against.
    pub fn display(&self) -> String {
        format!("{}({}){}", self.name, self.args.join(", "), self.note)
    }
}

/// A scripted, recording stand-in for the input + capture + app + clipboard +
/// shell + sleep surfaces at once. Tests build one, script the return values they
/// need, run the code under test, then assert on [`Recorder::calls`].
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Recorder {
    calls: Mutex<Vec<Call>>,
    scripted: Mutex<std::collections::HashMap<String, serde_json::Value>>,
    escape_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Pump ticks are counted separately from argument traces: the worker can
    /// finish before the interval fires (also true in the legacy Promise path).
    /// Pump lifetime assertions use PumpState; delayed-work tests assert ticks.
    ticks: std::sync::atomic::AtomicUsize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Recorder {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn record(&self, name: &str, args: Vec<String>) {
        self.lock_calls().push(Call::new(name, args));
    }

    pub fn lock_calls(&self) -> std::sync::MutexGuard<'_, Vec<Call>> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Every call, rendered.
    pub fn trace(&self) -> Vec<String> {
        self.lock_calls().iter().map(Call::display).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.lock_calls().iter().map(|c| c.name.clone()).collect()
    }

    pub fn count_of(&self, name: &str) -> usize {
        self.lock_calls().iter().filter(|c| c.name == name).count()
    }

    pub fn clear(&self) {
        self.lock_calls().clear();
        std::sync::atomic::AtomicUsize::store(&self.ticks, 0, std::sync::atomic::Ordering::SeqCst);
    }

    /// How many pump ticks were fired. Kept out of [`Recorder::trace`] — see the
    /// field comment.
    pub fn tick_count(&self) -> usize {
        self.ticks.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Script what a named call returns. Keyed by method name; the value shape
    /// is documented at each consumer.
    pub fn script(&self, name: &str, value: serde_json::Value) {
        self.lock_scripted().insert(name.to_owned(), value);
    }

    fn lock_scripted(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, serde_json::Value>> {
        self.scripted
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `scripted("captureExcluding")` -> the JSON, or `None`.
    fn scripted(&self, name: &str) -> Option<serde_json::Value> {
        self.lock_scripted().get(name).cloned()
    }

    /// Script an error for a call, exercising the throw paths.
    pub fn script_error(&self, name: &str, message: &str) {
        self.script(name, serde_json::json!({"__error": message}));
    }

    pub fn escape_hook(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.escape_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Convenience for assertions: the args of the first call with this name.
    pub fn first_args(&self, name: &str) -> Option<Vec<String>> {
        self.lock_calls()
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.args.clone())
    }
}

/// Shared error extraction for the scripted-return helpers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn scripted_error(value: &Option<serde_json::Value>) -> Option<String> {
    value
        .as_ref()
        .and_then(|v| v.get("__error"))
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// Render an f64 the way JS does: integral values lose the `.0`, so a
/// `moveMouse(12, 34)` assertion reads like the TypeScript call site.
pub fn js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_string(value: &str) -> String {
    format!("\"{value}\"")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_bool(value: bool) -> String {
    if value { "true" } else { "false" }.to_owned()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_opt_i64(value: Option<i64>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "undefined".to_owned(),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_opt_f64(value: Option<f64>) -> String {
    match value {
        Some(v) => js_number(v),
        None => "undefined".to_owned(),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_list(values: &[String]) -> String {
    format!("[{}]", values.join(", "))
}

// ---------------------------------------------------------------------------
// Recorder as each trait
// ---------------------------------------------------------------------------

impl InputSink for Recorder {
    fn move_mouse(&self, x: f64, y: f64, animated: bool) -> Result<(), String> {
        self.record(
            "moveMouse",
            vec![js_number(x), js_number(y), js_bool(animated)],
        );
        scripted_error(&self.scripted("moveMouse")).map_or(Ok(()), Err)
    }

    fn key(&self, name: &str, action: KeyAction) -> Result<(), String> {
        self.record("key", vec![js_string(name), js_string(action.as_str())]);
        scripted_error(&self.scripted("key")).map_or(Ok(()), Err)
    }

    fn keys(&self, parts: &[String]) -> Result<(), String> {
        let quoted: Vec<String> = parts.iter().map(|p| js_string(p)).collect();
        self.record("keys", vec![js_list(&quoted)]);
        scripted_error(&self.scripted("keys")).map_or(Ok(()), Err)
    }

    fn mouse_location(&self) -> Result<(f64, f64), String> {
        self.record("mouseLocation", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("mouseLocation")) {
            return Err(err);
        }
        Ok(match self.scripted("mouseLocation") {
            Some(v) => (
                v.get("x").and_then(|x| x.as_f64()).unwrap_or(0.0),
                v.get("y").and_then(|y| y.as_f64()).unwrap_or(0.0),
            ),
            None => (0.0, 0.0),
        })
    }

    fn mouse_button(
        &self,
        button: MouseButton,
        action: ButtonAction,
        click_count: u32,
    ) -> Result<(), String> {
        self.record(
            "mouseButton",
            vec![
                js_string(button.as_str()),
                js_string(action.as_str()),
                click_count.to_string(),
            ],
        );
        scripted_error(&self.scripted("mouseButton")).map_or(Ok(()), Err)
    }

    fn mouse_scroll(&self, amount: f64, direction: ScrollDirection) -> Result<(), String> {
        self.record(
            "mouseScroll",
            vec![js_number(amount), js_string(direction.as_str())],
        );
        scripted_error(&self.scripted("mouseScroll")).map_or(Ok(()), Err)
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        self.record("typeText", vec![js_string(text)]);
        scripted_error(&self.scripted("typeText")).map_or(Ok(()), Err)
    }

    fn frontmost_app(&self) -> Result<Option<FrontmostAppInfo>, String> {
        self.record("getFrontmostAppInfo", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("getFrontmostAppInfo")) {
            return Err(err);
        }
        Ok(match self.scripted("getFrontmostAppInfo") {
            Some(v) if v.is_object() => Some(FrontmostAppInfo {
                bundle_id: v
                    .get("bundleId")
                    .and_then(|b| b.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                app_name: v
                    .get("appName")
                    .and_then(|a| a.as_str())
                    .unwrap_or_default()
                    .to_owned(),
            }),
            _ => None,
        })
    }
}

impl ScreenCapture for Recorder {
    fn capture_excluding(
        &self,
        allowed_bundle_ids: &[String],
        jpeg_quality: f64,
        target_width: f64,
        target_height: f64,
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        self.record(
            "captureExcluding",
            vec![
                js_list(
                    &allowed_bundle_ids
                        .iter()
                        .map(|s| js_string(s))
                        .collect::<Vec<_>>(),
                ),
                js_number(jpeg_quality),
                js_number(target_width),
                js_number(target_height),
                js_opt_i64(display_id),
            ],
        );
        scripted_shot("captureExcluding", self)
    }

    fn capture_region(
        &self,
        allowed_bundle_ids: &[String],
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        out_width: f64,
        out_height: f64,
        jpeg_quality: f64,
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        self.record(
            "captureRegion",
            vec![
                js_list(
                    &allowed_bundle_ids
                        .iter()
                        .map(|s| js_string(s))
                        .collect::<Vec<_>>(),
                ),
                js_number(x),
                js_number(y),
                js_number(w),
                js_number(h),
                js_number(out_width),
                js_number(out_height),
                js_number(jpeg_quality),
                js_opt_i64(display_id),
            ],
        );
        scripted_shot("captureRegion", self)
    }

    fn resolve_prepare_capture(
        &self,
        allowed_bundle_ids: &[String],
        host_bundle_id: &str,
        jpeg_quality: f64,
        target_width: f64,
        target_height: f64,
        display_id: Option<i64>,
        auto_resolve: bool,
        do_hide: Option<bool>,
    ) -> Result<ResolvePrepareCaptureResult, String> {
        self.record(
            "resolvePrepareCapture",
            vec![
                js_list(
                    &allowed_bundle_ids
                        .iter()
                        .map(|s| js_string(s))
                        .collect::<Vec<_>>(),
                ),
                js_string(host_bundle_id),
                js_number(jpeg_quality),
                js_number(target_width),
                js_number(target_height),
                js_opt_i64(display_id),
                js_bool(auto_resolve),
                match do_hide {
                    Some(v) => js_bool(v),
                    None => "undefined".to_owned(),
                },
            ],
        );
        if let Some(err) = scripted_error(&self.scripted("resolvePrepareCapture")) {
            return Err(err);
        }
        let shot = scripted_shot("resolvePrepareCapture", self)?;
        Ok(match self.scripted("resolvePrepareCapture") {
            Some(v) => ResolvePrepareCaptureResult {
                shot,
                hidden: string_vec(v.get("hidden")),
                activated: v
                    .get("activated")
                    .and_then(|a| a.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                display_id: v.get("displayId").and_then(|d| d.as_i64()).unwrap_or(0),
            },
            None => ResolvePrepareCaptureResult {
                shot,
                hidden: Vec::new(),
                activated: None,
                display_id: 0,
            },
        })
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn string_vec(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn scripted_shot(name: &str, rec: &Recorder) -> Result<ScreenshotResult, String> {
    if let Some(err) = scripted_error(&rec.scripted(name)) {
        return Err(err);
    }
    Ok(match rec.scripted(name) {
        Some(v) => ScreenshotResult {
            base64: v
                .get("base64")
                .and_then(|b| b.as_str())
                .unwrap_or_default()
                .to_owned(),
            width: v.get("width").and_then(|w| w.as_f64()).unwrap_or(0.0),
            height: v.get("height").and_then(|h| h.as_f64()).unwrap_or(0.0),
            display_width: v
                .get("displayWidth")
                .and_then(|w| w.as_f64())
                .unwrap_or(0.0),
            display_height: v
                .get("displayHeight")
                .and_then(|h| h.as_f64())
                .unwrap_or(0.0),
            origin_x: v.get("originX").and_then(|o| o.as_f64()).unwrap_or(0.0),
            origin_y: v.get("originY").and_then(|o| o.as_f64()).unwrap_or(0.0),
            display_id: v.get("displayId").and_then(|d| d.as_i64()),
        },
        None => ScreenshotResult::default(),
    })
}

impl NativeSurface for Recorder {
    fn drain_main_run_loop(&self) {
        // Counted, not traced: the tick races the worker thread by design.
        self.ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn display_size(&self, display_id: Option<i64>) -> Result<DisplayGeometry, String> {
        self.record("display.getSize", vec![js_opt_i64(display_id)]);
        if let Some(err) = scripted_error(&self.scripted("display.getSize")) {
            return Err(err);
        }
        Ok(match self.scripted("display.getSize") {
            Some(v) => DisplayGeometry {
                display_id: v.get("displayId").and_then(|d| d.as_i64()).unwrap_or(0),
                width: v.get("width").and_then(|w| w.as_f64()).unwrap_or(0.0),
                height: v.get("height").and_then(|h| h.as_f64()).unwrap_or(0.0),
                scale_factor: v.get("scaleFactor").and_then(|s| s.as_f64()).unwrap_or(1.0),
                origin_x: v.get("originX").and_then(|o| o.as_f64()).unwrap_or(0.0),
                origin_y: v.get("originY").and_then(|o| o.as_f64()).unwrap_or(0.0),
            },
            None => DisplayGeometry {
                // The values `executor.ts` sees on a 2x Retina laptop, chosen so
                // the pre-size maths is exercised rather than trivialised.
                display_id: display_id.unwrap_or(0),
                width: 1440.0,
                height: 900.0,
                scale_factor: 2.0,
                origin_x: 0.0,
                origin_y: 0.0,
            },
        })
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, String> {
        self.record("display.listAll", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("display.listAll")) {
            return Err(err);
        }
        // A list call is one native delegation, not a synthetic getSize call.
        let values = self.scripted("display.listAll").unwrap_or_else(
            || serde_json::json!([{"displayId":0,"width":1440,"height":900,"scaleFactor":2}]),
        );
        let displays = values
            .as_array()
            .ok_or("scripted display.listAll must be an array")?;
        Ok(displays
            .iter()
            .map(|v| DisplayGeometry {
                display_id: v
                    .get("displayId")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                width: v
                    .get("width")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                height: v
                    .get("height")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                scale_factor: v
                    .get("scaleFactor")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(1.0),
                origin_x: v
                    .get("originX")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
                origin_y: v
                    .get("originY")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0),
            })
            .collect())
    }

    fn prepare_display(
        &self,
        allowlist: &[String],
        host_bundle_id: &str,
        display_id: Option<i64>,
    ) -> Result<PrepareDisplayResult, String> {
        self.record(
            "apps.prepareDisplay",
            vec![
                js_list(&allowlist.iter().map(|s| js_string(s)).collect::<Vec<_>>()),
                js_string(host_bundle_id),
                js_opt_i64(display_id),
            ],
        );
        if let Some(err) = scripted_error(&self.scripted("apps.prepareDisplay")) {
            return Err(err);
        }
        Ok(match self.scripted("apps.prepareDisplay") {
            Some(v) => PrepareDisplayResult {
                activated: v
                    .get("activated")
                    .and_then(|a| a.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                hidden: string_vec(v.get("hidden")),
            },
            None => PrepareDisplayResult::default(),
        })
    }

    fn preview_hide_set(
        &self,
        allowlist: &[String],
        display_id: Option<i64>,
    ) -> Result<Vec<AppIdentity>, String> {
        self.record(
            "apps.previewHideSet",
            vec![
                js_list(&allowlist.iter().map(|s| js_string(s)).collect::<Vec<_>>()),
                js_opt_i64(display_id),
            ],
        );
        scripted_apps(self, "apps.previewHideSet")
    }

    fn find_window_displays(&self, bundle_ids: &[String]) -> Result<Vec<WindowDisplays>, String> {
        self.record(
            "apps.findWindowDisplays",
            vec![js_list(
                &bundle_ids.iter().map(|s| js_string(s)).collect::<Vec<_>>(),
            )],
        );
        if let Some(err) = scripted_error(&self.scripted("apps.findWindowDisplays")) {
            return Err(err);
        }
        Ok(match self.scripted("apps.findWindowDisplays") {
            Some(v) if v.is_array() => v
                .as_array()
                .unwrap()
                .iter()
                .map(|item| WindowDisplays {
                    bundle_id: item
                        .get("bundleId")
                        .and_then(|b| b.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    display_ids: item
                        .get("displayIds")
                        .and_then(|d| d.as_array())
                        .map(|a| a.iter().filter_map(|i| i.as_i64()).collect())
                        .unwrap_or_default(),
                })
                .collect(),
            _ => bundle_ids
                .iter()
                .map(|id| WindowDisplays {
                    bundle_id: id.clone(),
                    display_ids: vec![0],
                })
                .collect(),
        })
    }

    fn app_under_point(&self, x: f64, y: f64) -> Result<Option<AppIdentity>, String> {
        self.record("apps.appUnderPoint", vec![js_number(x), js_number(y)]);
        let mut apps = scripted_apps(self, "apps.appUnderPoint")?;
        Ok(apps.pop())
    }

    fn list_installed(&self) -> Result<Vec<InstalledApp>, String> {
        self.record("apps.listInstalled", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("apps.listInstalled")) {
            return Err(err);
        }
        Ok(match self.scripted("apps.listInstalled") {
            Some(v) if v.is_array() => v
                .as_array()
                .unwrap()
                .iter()
                .map(|item| InstalledApp {
                    bundle_id: item
                        .get("bundleId")
                        .and_then(|b| b.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    display_name: item
                        .get("displayName")
                        .and_then(|d| d.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    path: item
                        .get("path")
                        .and_then(|p| p.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    fn icon_data_url(&self, path: &str) -> Option<String> {
        self.record("apps.iconDataUrl", vec![js_string(path)]);
        self.scripted("apps.iconDataUrl")
            .and_then(|v| v.as_str().map(str::to_owned))
    }

    fn list_running(&self) -> Result<Vec<RunningApp>, String> {
        self.record("apps.listRunning", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("apps.listRunning")) {
            return Err(err);
        }
        Ok(match self.scripted("apps.listRunning") {
            Some(v) if v.is_array() => v
                .as_array()
                .unwrap()
                .iter()
                .map(|item| RunningApp {
                    bundle_id: item
                        .get("bundleId")
                        .and_then(|b| b.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    display_name: item
                        .get("displayName")
                        .and_then(|d| d.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    pid: item.get("pid").and_then(|p| p.as_i64()),
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    fn open_app(&self, bundle_id: &str) -> Result<(), String> {
        self.record("apps.open", vec![js_string(bundle_id)]);
        scripted_error(&self.scripted("apps.open")).map_or(Ok(()), Err)
    }

    fn unhide(&self, bundle_ids: &[String]) -> Result<(), String> {
        self.record(
            "apps.unhide",
            vec![js_list(
                &bundle_ids.iter().map(|s| js_string(s)).collect::<Vec<_>>(),
            )],
        );
        scripted_error(&self.scripted("apps.unhide")).map_or(Ok(()), Err)
    }

    fn check_accessibility(&self) -> bool {
        self.record("tcc.checkAccessibility", Vec::new());
        self.scripted("tcc.checkAccessibility")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    fn check_screen_recording(&self) -> bool {
        self.record("tcc.checkScreenRecording", Vec::new());
        self.scripted("tcc.checkScreenRecording")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    fn register_escape(&self, on_escape: Arc<dyn Fn() + Send + Sync>) -> bool {
        self.record("hotkey.registerEscape", Vec::new());
        let ok = self
            .scripted("hotkey.registerEscape")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if ok {
            *self
                .escape_hook
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(on_escape);
        } else {
            // Legacy: `registerEscape` returned false, no tap, no retain.
            let _ = &on_escape;
        }
        ok
    }

    fn unregister_hotkey(&self) -> Result<(), String> {
        self.record("hotkey.unregister", Vec::new());
        *self
            .escape_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        scripted_error(&self.scripted("hotkey.unregister")).map_or(Ok(()), Err)
    }

    fn notify_expected_escape(&self) {
        self.record("hotkey.notifyExpectedEscape", Vec::new());
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn scripted_apps(rec: &Recorder, name: &str) -> Result<Vec<AppIdentity>, String> {
    if let Some(err) = scripted_error(&rec.scripted(name)) {
        return Err(err);
    }
    Ok(match rec.scripted(name) {
        Some(v) if v.is_array() => v
            .as_array()
            .unwrap()
            .iter()
            .map(|item| AppIdentity {
                bundle_id: item
                    .get("bundleId")
                    .and_then(|b| b.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                display_name: item
                    .get("displayName")
                    .and_then(|d| d.as_str())
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect(),
        Some(v) if v.is_object() => vec![AppIdentity {
            bundle_id: v
                .get("bundleId")
                .and_then(|b| b.as_str())
                .unwrap_or_default()
                .to_owned(),
            display_name: v
                .get("displayName")
                .and_then(|d| d.as_str())
                .unwrap_or_default()
                .to_owned(),
        }],
        _ => Vec::new(),
    })
}

impl Clipboard for Recorder {
    fn read(&self) -> Result<String, String> {
        self.record("clipboard.read", Vec::new());
        if let Some(err) = scripted_error(&self.scripted("clipboard.read")) {
            return Err(err);
        }
        Ok(self
            .scripted("clipboard.read")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default())
    }

    fn write(&self, text: &str) -> Result<(), String> {
        self.record("clipboard.write", vec![js_string(text)]);
        scripted_error(&self.scripted("clipboard.write")).map_or(Ok(()), Err)
    }
}

impl Shell for Recorder {
    fn run(&self, command: &str, args: &[String], input: Option<&str>) -> ExecOutput {
        let mut rendered = vec![js_string(command)];
        rendered.push(js_list(
            &args.iter().map(|a| js_string(a)).collect::<Vec<_>>(),
        ));
        rendered.push(match input {
            Some(text) => js_string(text),
            None => "undefined".to_owned(),
        });
        self.record("execFileNoThrow", rendered);
        let scripted = self.scripted("execFileNoThrow");
        if let Some(err) = scripted_error(&scripted) {
            return ExecOutput {
                code: -1,
                stdout: String::new(),
                stderr: err,
            };
        }
        match scripted {
            Some(v) => ExecOutput {
                code: v.get("code").and_then(|c| c.as_i64()).unwrap_or(0) as i32,
                stdout: v
                    .get("stdout")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_owned(),
                stderr: v
                    .get("stderr")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_owned(),
            },
            None => ExecOutput::ok(""),
        }
    }
}

impl Sleep for Recorder {
    fn sleep_ms(&self, ms: f64) {
        self.record("sleep", vec![js_number(ms)]);
    }
}

// ---------------------------------------------------------------------------
// The fail-closed production host
// ---------------------------------------------------------------------------

pub mod host {
    //! Everything a real desktop needs, in one place, answering "no".
    //!
    //! [`UnsupportedHost`] is what [`super::super::host_adapter`] installs when
    //! the native module is absent. It exists so the *absence* is an error the
    //! tool reports, never a silent success — the failure mode the runbook calls
    //! out for stubs.

    use super::*;

    /// Every native call fails with the legacy loader's own message
    /// (`swiftLoader.ts:11`).
    #[derive(Clone, Copy, Debug, Default)]
    pub struct UnsupportedHost {
        pub reason: &'static str,
    }

    pub const MACOS_ONLY: &str =
        "@ant/computer-use-swift is macOS-only. Use platforms/ for cross-platform.";

    impl UnsupportedHost {
        pub fn new() -> Self {
            Self { reason: MACOS_ONLY }
        }
        fn fail<T>(&self) -> Result<T, String> {
            Err(self.reason.to_owned())
        }
    }

    impl ScreenCapture for UnsupportedHost {
        fn capture_excluding(
            &self,
            _allowed: &[String],
            _quality: f64,
            _w: f64,
            _h: f64,
            _display_id: Option<i64>,
        ) -> Result<ScreenshotResult, String> {
            self.fail()
        }
        fn capture_region(
            &self,
            _allowed: &[String],
            _x: f64,
            _y: f64,
            _w: f64,
            _h: f64,
            _ow: f64,
            _oh: f64,
            _quality: f64,
            _display_id: Option<i64>,
        ) -> Result<ScreenshotResult, String> {
            self.fail()
        }
        fn resolve_prepare_capture(
            &self,
            _allowed: &[String],
            _host: &str,
            _quality: f64,
            _w: f64,
            _h: f64,
            _display_id: Option<i64>,
            _auto_resolve: bool,
            _do_hide: Option<bool>,
        ) -> Result<ResolvePrepareCaptureResult, String> {
            self.fail()
        }
    }

    impl NativeSurface for UnsupportedHost {
        fn drain_main_run_loop(&self) {}
        fn display_size(&self, _display_id: Option<i64>) -> Result<DisplayGeometry, String> {
            self.fail()
        }
        fn list_displays(&self) -> Result<Vec<DisplayGeometry>, String> {
            self.fail()
        }
        fn prepare_display(
            &self,
            _allowlist: &[String],
            _host: &str,
            _display_id: Option<i64>,
        ) -> Result<PrepareDisplayResult, String> {
            self.fail()
        }
        fn preview_hide_set(
            &self,
            _allowlist: &[String],
            _display_id: Option<i64>,
        ) -> Result<Vec<AppIdentity>, String> {
            self.fail()
        }
        fn find_window_displays(
            &self,
            _bundle_ids: &[String],
        ) -> Result<Vec<WindowDisplays>, String> {
            self.fail()
        }
        fn app_under_point(&self, _x: f64, _y: f64) -> Result<Option<AppIdentity>, String> {
            self.fail()
        }
        fn list_installed(&self) -> Result<Vec<InstalledApp>, String> {
            self.fail()
        }
        fn icon_data_url(&self, _path: &str) -> Option<String> {
            None
        }
        fn list_running(&self) -> Result<Vec<RunningApp>, String> {
            self.fail()
        }
        fn open_app(&self, _bundle_id: &str) -> Result<(), String> {
            self.fail()
        }
        fn unhide(&self, _bundle_ids: &[String]) -> Result<(), String> {
            self.fail()
        }
        fn check_accessibility(&self) -> bool {
            false
        }
        fn check_screen_recording(&self) -> bool {
            false
        }
        fn register_escape(&self, _on_escape: Arc<dyn Fn() + Send + Sync>) -> bool {
            false
        }
        fn unregister_hotkey(&self) -> Result<(), String> {
            self.fail()
        }
        fn notify_expected_escape(&self) {}
    }
}

// ---------------------------------------------------------------------------
// Production clipboard / shell (compiled, never run by a test)
// ---------------------------------------------------------------------------

pub mod system {
    //! The real child-process side. These types are the only place in this lane
    //! that spawns anything, and **no test in this module calls them** — the
    //! command selection is verified through [`super::Recorder`] and by asserting
    //! on the built argument vectors.

    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    /// `executor.ts:70-125`'s child-process paths.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct ExecShell;

    impl Shell for ExecShell {
        fn run(&self, command: &str, args: &[String], input: Option<&str>) -> ExecOutput {
            let mut child = match Command::new(command)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    return ExecOutput {
                        code: -1,
                        stdout: String::new(),
                        stderr: err.to_string(),
                    };
                }
            };
            if let Some(text) = input {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
            }
            match child.wait_with_output() {
                Ok(out) => ExecOutput {
                    code: out.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
                Err(err) => ExecOutput {
                    code: -1,
                    stdout: String::new(),
                    stderr: err.to_string(),
                },
            }
        }
    }

    /// The per-platform clipboard, driven through [`Shell`] so the command
    /// selection is the same testable decision it is in TypeScript.
    pub struct CommandClipboard {
        shell: Arc<dyn Shell>,
        platform: String,
    }

    impl CommandClipboard {
        pub fn new(shell: Arc<dyn Shell>, platform: impl Into<String>) -> Self {
            Self {
                shell,
                platform: platform.into(),
            }
        }

        /// `executor.ts:72-95` — which command reads the clipboard, and with what
        /// argv.
        pub fn read_command(platform: &str) -> (String, Vec<String>) {
            match platform {
                "win32" => (
                    "powershell".to_owned(),
                    vec![
                        "-NoProfile".to_owned(),
                        "-Command".to_owned(),
                        "Get-Clipboard".to_owned(),
                    ],
                ),
                "linux" => (
                    "xclip".to_owned(),
                    vec![
                        "-selection".to_owned(),
                        "clipboard".to_owned(),
                        "-o".to_owned(),
                    ],
                ),
                _ => ("pbpaste".to_owned(), Vec::new()),
            }
        }

        /// `executor.ts:98-125` — which command writes it. The Windows arm
        /// reproduces the single-quote doubling at `:100` verbatim.
        pub fn write_command(platform: &str, text: &str) -> (String, Vec<String>) {
            match platform {
                "win32" => (
                    "powershell".to_owned(),
                    vec![
                        "-NoProfile".to_owned(),
                        "-Command".to_owned(),
                        format!("Set-Clipboard -Value '{}'", text.replace('\'', "''")),
                    ],
                ),
                "linux" => (
                    "xclip".to_owned(),
                    vec!["-selection".to_owned(), "clipboard".to_owned()],
                ),
                _ => ("pbcopy".to_owned(), Vec::new()),
            }
        }

        fn error_for(program: &str, code: i32) -> String {
            // The three legacy throw sites, `executor.ts:76`, `:85`, `:93`.
            format!("{program} exited with code {code}")
        }
    }

    impl Clipboard for CommandClipboard {
        fn read(&self) -> Result<String, String> {
            let (program, args) = Self::read_command(&self.platform);
            let out = self.shell.run(&program, &args, None);
            if out.code != 0 {
                // Windows keeps its distinct wording (`PowerShell Get-Clipboard
                // exited with code N`), so the program name is the full label.
                return Err(match self.platform.as_str() {
                    "win32" => format!("PowerShell Get-Clipboard exited with code {}", out.code),
                    _ => Self::error_for(&program, out.code),
                });
            }
            Ok(out.stdout)
        }

        fn write(&self, text: &str) -> Result<(), String> {
            let (program, args) = Self::write_command(&self.platform, text);
            let input = if self.platform == "win32" {
                None
            } else {
                Some(text)
            };
            let out = self.shell.run(&program, &args, input);
            if out.code != 0 {
                return Err(match self.platform.as_str() {
                    "win32" => format!("PowerShell Set-Clipboard exited with code {}", out.code),
                    _ => Self::error_for(&program, out.code),
                });
            }
            Ok(())
        }
    }
}









































































































































































































































































 
