//! Port of `src/utils/computerUse/platforms/` — the cross-platform back-end
//! contract (`types.ts`, `index.ts`) and the two adapter objects
//! `executor.ts:317-379` builds on top of it.
//!
//! ## Why this shape
//!
//! Legacy has one interface per capability group (`InputPlatform`,
//! `ScreenshotPlatform`, `DisplayPlatform`, `AppsPlatform`) and a `loadPlatform()`
//! dispatcher that picks a backend by `process.platform`. `executor.ts` then wraps
//! that platform in **two adapter objects**: an inline
//! `apps/display/screenshot/resolvePrepareCapture` shim (`executor.ts:317-355`)
//! and a `getInput()` mapper (`executor.ts:361-379`), so that all 17 executor call
//! sites can say `cu.xxx` / `getInput().xxx` without per-site branching. Those two
//! adapters are the actual behaviour in this file — they translate the MCP
//! executor's expectations onto the narrower platform interface — so they are
//! ported here as [`PlatformHost`] and [`PlatformInput`] and tested directly.
//!
//! Every adapter method delegates to a [`Platform`] trait object; the recorder in
//! [`crate::computer_use::seams`] is what the tests drive it with. The only real
//! back-end left is PowerShell/Win32, described in `win32.rs`; the xdotool/scrot
//! and Swift back-ends were deleted with the non-Windows targets (round 120).

use std::sync::Arc;

use crate::computer_use::seams::{
    AppIdentity, DisplayGeometry, InputSink, InstalledApp, KeyAction, MouseButton,
    PrepareDisplayResult, ResolvePrepareCaptureResult, RunningApp, ScreenshotResult,
    ScrollDirection, WindowDisplays,
};

/// `platforms/types.ts:13-17` — `WindowHandle`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowHandle {
    /// Windows: HWND string (legacy `platforms/types.ts:13-17` also documents the
    /// macOS bundleId and Linux window ID; those back-ends are gone here).
    pub id: String,
    pub pid: i64,
    pub title: String,
    pub exe_path: Option<String>,
}

/// `platforms/types.ts:26-31` — `DisplayInfo`. Note this is *narrower* than
/// `DisplayGeometry`: no origin, and `displayId` mandatory. The adapter fills the
/// gap the way legacy's spread does.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlatformDisplayInfo {
    pub width: f64,
    pub height: f64,
    pub scale_factor: Option<f64>,
    pub display_id: Option<i64>,
}

/// `platforms/types.ts:59-74` — Mode A global input, plus Mode B window-bound
/// input (Windows only, optional).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait InputPlatform: Send + Sync {
    fn move_mouse(&self, x: f64, y: f64) -> Result<(), String>;
    fn click(&self, x: f64, y: f64, button: MouseButton) -> Result<(), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn key(&self, name: &str, action: KeyAction) -> Result<(), String>;
    fn keys(&self, parts: &[String]) -> Result<(), String>;
    fn scroll(&self, amount: f64, direction: ScrollDirection) -> Result<(), String>;
    fn mouse_location(&self) -> Result<(f64, f64), String>;

    /// Mode B. `platforms/types.ts:70-73` — all four are optional in the
    /// interface, so the default is "this backend cannot do window-bound input".
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn send_char(&self, _hwnd: &str, _char: &str) -> Result<(), String> {
        Err(WINDOW_BOUND_UNSUPPORTED.to_owned())
    }
    fn send_key(&self, _hwnd: &str, _vk: i64, _down: bool) -> Result<(), String> {
        Err(WINDOW_BOUND_UNSUPPORTED.to_owned())
    }
    fn send_click(
        &self,
        _hwnd: &str,
        _x: f64,
        _y: f64,
        _button: MouseButton,
    ) -> Result<(), String> {
        Err(WINDOW_BOUND_UNSUPPORTED.to_owned())
    }
    fn send_text(&self, _hwnd: &str, _text: &str) -> Result<(), String> {
        Err(WINDOW_BOUND_UNSUPPORTED.to_owned())
    }
}

/// The message the platform interface produces when a backend has no Mode B.
pub const WINDOW_BOUND_UNSUPPORTED: &str = "window-bound input is not supported here";

/// `platforms/types.ts:80-87`.
pub trait ScreenshotPlatform: Send + Sync {
    /// Full-screen capture. Returns JPEG base64.
    fn capture_screen(&self, display_id: Option<i64>) -> Result<ScreenshotResult, String>;
    fn capture_region(&self, x: f64, y: f64, w: f64, h: f64) -> Result<ScreenshotResult, String>;
    /// `captureWindow?` — `None` models "this backend has no window capture".
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn capture_window(&self, _hwnd: &str) -> Result<Option<ScreenshotResult>, String> {
        Ok(None)
    }
}

/// `platforms/types.ts:93-96`.
pub trait DisplayPlatform: Send + Sync {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn list_all(&self) -> Vec<PlatformDisplayInfo>;
    fn get_size(&self, display_id: Option<i64>) -> PlatformDisplayInfo;
}

/// `platforms/types.ts:102-108`.
pub trait AppsPlatform: Send + Sync {
    fn list_running(&self) -> Vec<WindowHandle>;
    fn list_installed(&self) -> Result<Vec<crate::computer_use::seams::InstalledApp>, String>;
    fn open(&self, name: &str) -> Result<(), String>;
    fn get_frontmost_app(&self) -> Option<FrontmostApp>;
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn find_window_by_title(&self, title: &str) -> Option<WindowHandle>;
}

/// `platforms/types.ts:39-42` — `FrontmostAppInfo` (`{id, appName}`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrontmostApp {
    pub id: String,
    pub app_name: String,
}

/// `platforms/index.ts:10-15` — the four groups one backend implements.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Platform {
    pub input: Arc<dyn InputPlatform>,
    pub screenshot: Arc<dyn ScreenshotPlatform>,
    pub display: Arc<dyn DisplayPlatform>,
    pub apps: Arc<dyn AppsPlatform>,
    /// `platforms/win32.ts:144` — `getBoundHwnd()`. Present as a field so the
    /// executor's frontmost branch is uniform; the win32 back-end supplies
    /// [`crate::computer_use::win32::get_bound_hwnd`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub bound_hwnd: fn() -> Option<i64>,
    /// `platforms/index.ts:33` — the unsupported-platform error text needs the
    /// raw platform string.
    pub name: &'static str,
}

impl Platform {
    /// `platforms/index.ts:19-37` — the dispatcher's error, verbatim.
    pub fn unsupported_message(platform: &str) -> String {
        format!("Computer Use not supported on {platform}")
    }
}

/// `platforms/index.ts:19-37` — `loadPlatform()`. Legacy `switch`es on
/// `process.platform`; this crate is Windows-only (`main.rs` carries a
/// `compile_error!` for every other target), so `win32` — whose concrete
/// back-end is [`crate::computer_use::win32::windows_platform`] — is the only
/// arm, and every other name gets legacy's verbatim unsupported-platform error.
/// The darwin and linux back-ends were deleted with the non-Windows targets
/// (round 120) rather than left compiled and unselectable.
///
/// The `shell` is the [`crate::computer_use::seams::Shell`] the executor owns;
/// legacy reaches a module-global `ps()`/`Bun.spawnSync`, so the Rust port must
/// take the seam as an argument rather than construct it.
pub fn load_platform(
    platform: &str,
    shell: Arc<dyn crate::computer_use::seams::Shell>,
) -> Result<Platform, String> {
    match platform {
        "win32" => Ok(crate::computer_use::win32::windows_platform(shell)),
        other => Err(Platform::unsupported_message(other)),
    }
}

// ---------------------------------------------------------------------------
// executor.ts:317-355 — the `cu` shim
// ---------------------------------------------------------------------------

/// `executor.ts:317-355`. Legacy's `const cu = cuNative ?? { apps: {...}, display:
/// {...}, screenshot: {...}, resolvePrepareCapture: ... }` object literal, method
/// by method. The non-obvious mappings are all preserved and each carries its
/// source line:
///
/// - `prepareDisplay` / `unhide` are **no-ops** on this path (`:319`, `:334`) —
///   there is no compositor-level hide on Windows/Linux.
/// - `previewHideSet` returns `[]` (`:320`).
/// - `findWindowDisplays` maps every requested id onto display `[0]` (`:321`).
/// - `appUnderPoint` is answered with the *frontmost* app (`:322-325`) — the
///   platform interface has no hit-test.
/// - `listInstalled` renames `id` -> `bundleId` (`:326-328`).
/// - `iconDataUrl` is always `null` (`:329`).
/// - `listRunning` maps a `WindowHandle`'s **title** into `displayName` (`:330-332`).
/// - `display.getSize` defaults `scaleFactor` to 1 and `displayId` to 0 (`:337-340`).
/// - `screenshot.captureExcluding(...args)` passes `args[4]` through as the
///   display id — the 5th positional argument, exactly as the source indexes it
///   (`:344`).
/// - `captureRegion(_, x, y, w, h, ...)` **discards the first argument** (the
///   allow-list, which this path cannot honour) and the output dimensions
///   (`:345-347`).
/// - `resolvePrepareCapture` fills `hidden: []` and `displayId: displayId ?? 0`
///   (`:348-354`).
pub struct PlatformHost {
    platform: Arc<Platform>,
}

impl PlatformHost {
    pub fn new(platform: Arc<Platform>) -> Self {
        Self { platform }
    }
}

// `ComputerUseHost` is provided by the blanket impl in `seams.rs` (PlatformHost
// implements both of its supertraits), so it is not implemented here.

impl crate::computer_use::seams::ScreenCapture for PlatformHost {
    fn capture_excluding(
        &self,
        _allowed: &[String],
        _quality: f64,
        _target_width: f64,
        _target_height: f64,
        display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        // `:344` — `platform.screenshot.captureScreen(args[4])`.
        self.platform.screenshot.capture_screen(display_id)
    }

    fn capture_region(
        &self,
        _allowed: &[String],
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        _out_width: f64,
        _out_height: f64,
        _quality: f64,
        _display_id: Option<i64>,
    ) -> Result<ScreenshotResult, String> {
        // `:345-347` — `_a` (allow-list) and every argument past `h` dropped.
        self.platform.screenshot.capture_region(x, y, w, h)
    }

    fn resolve_prepare_capture(
        &self,
        _allowed: &[String],
        _host: &str,
        _quality: f64,
        _target_width: f64,
        _target_height: f64,
        display_id: Option<i64>,
        _auto_resolve: bool,
        _do_hide: Option<bool>,
    ) -> Result<ResolvePrepareCaptureResult, String> {
        // `:348-354`.
        let shot = self.platform.screenshot.capture_screen(display_id)?;
        Ok(ResolvePrepareCaptureResult {
            shot,
            hidden: Vec::new(),
            activated: None,
            display_id: display_id.unwrap_or(0),
        })
    }
}

impl crate::computer_use::seams::NativeSurface for PlatformHost {
    fn drain_main_run_loop(&self) {
        // No CFRunLoop off macOS. `drainRunLoop` never starts the pump either,
        // so this is never called; it exists because the trait requires it.
    }

    fn display_size(&self, display_id: Option<i64>) -> Result<DisplayGeometry, String> {
        // `:336-340` — `{...d, scaleFactor: d.scaleFactor ?? 1, displayId: d.displayId ?? 0}`.
        let d = self.platform.display.get_size(display_id);
        Ok(DisplayGeometry {
            display_id: d.display_id.unwrap_or(0),
            width: d.width,
            height: d.height,
            scale_factor: d.scale_factor.unwrap_or(1.0),
            origin_x: 0.0,
            origin_y: 0.0,
        })
    }

    fn list_displays(&self) -> Result<Vec<DisplayGeometry>, String> {
        // `:341` — passed straight through, so the same `?? 1 / ?? 0` filling
        // does *not* happen on this path in legacy either (it returns the raw
        // `DisplayInfo[]`). Reproduced: origins default to zero because
        // `DisplayInfo` has none.
        Ok(self
            .platform
            .display
            .list_all()
            .into_iter()
            .map(|d| DisplayGeometry {
                display_id: d.display_id.unwrap_or(0),
                width: d.width,
                height: d.height,
                scale_factor: d.scale_factor.unwrap_or(1.0),
                origin_x: 0.0,
                origin_y: 0.0,
            })
            .collect())
    }

    fn prepare_display(
        &self,
        _allowlist: &[String],
        _host: &str,
        _display_id: Option<i64>,
    ) -> Result<PrepareDisplayResult, String> {
        // `:319` — `async () => ({activated: '', hidden: []})`.
        Ok(PrepareDisplayResult::default())
    }

    fn preview_hide_set(
        &self,
        _allowlist: &[String],
        _display_id: Option<i64>,
    ) -> Result<Vec<AppIdentity>, String> {
        // `:320`.
        Ok(Vec::new())
    }

    fn find_window_displays(&self, bundle_ids: &[String]) -> Result<Vec<WindowDisplays>, String> {
        // `:321` — `ids.map(b => ({bundleId: b, displayIds: [0]}))`.
        Ok(bundle_ids
            .iter()
            .map(|id| WindowDisplays {
                bundle_id: id.clone(),
                display_ids: vec![0],
            })
            .collect())
    }

    fn app_under_point(&self, _x: f64, _y: f64) -> Result<Option<AppIdentity>, String> {
        // `:322-325`.
        Ok(self
            .platform
            .apps
            .get_frontmost_app()
            .map(|info| AppIdentity {
                bundle_id: info.id,
                display_name: info.app_name,
            }))
    }

    fn list_installed(&self) -> Result<Vec<InstalledApp>, String> {
        // `:326-328` — `id` renamed to `bundleId`.
        self.platform.apps.list_installed()
    }

    fn icon_data_url(&self, _path: &str) -> Option<String> {
        // `:329` — `() => null`.
        None
    }

    fn list_running(&self) -> Result<Vec<RunningApp>, String> {
        // `:330-332` — `{bundleId: w.id, displayName: w.title}`.
        Ok(self
            .platform
            .apps
            .list_running()
            .into_iter()
            .map(|w| RunningApp {
                bundle_id: w.id,
                display_name: w.title,
                pid: None,
            })
            .collect())
    }

    fn open_app(&self, bundle_id: &str) -> Result<(), String> {
        // `:333`.
        self.platform.apps.open(bundle_id)
    }

    fn unhide(&self, _bundle_ids: &[String]) -> Result<(), String> {
        // `:334`.
        Ok(())
    }

    fn check_accessibility(&self) -> bool {
        // `hostAdapter.ts:47` gates the TCC probe on darwin, so this path is
        // unreachable in legacy too; true is what `ensureOsPermissions` returns
        // for a non-darwin host.
        true
    }

    fn check_screen_recording(&self) -> bool {
        // Same reasoning as `check_accessibility`.
        true
    }

    fn register_escape(&self, _on_escape: Arc<dyn Fn() + Send + Sync>) -> bool {
        // `escHotkey.ts:26` — off-darwin never reaches the host at all.
        false
    }

    fn unregister_hotkey(&self) -> Result<(), String> {
        Ok(())
    }

    fn notify_expected_escape(&self) {}
}

// ---------------------------------------------------------------------------
// executor.ts:361-379 — the getInput() mapper
// ---------------------------------------------------------------------------

/// `executor.ts:361-379` — the non-darwin arm of `getInput()`, which presents a
/// [`Platform`] as an [`InputSink`]. Two mappings are load-bearing quirks of the
/// source:
///
/// - `mouseButton(btn, action, count)` calls `platform.click(0, 0, btn)`.
///   Coordinates are hardcoded to `(0, 0)` because "real coords handled by caller
///   via moveMouse" (`:370`); the click therefore happens at wherever `moveMouse`
///   last put the cursor, and on a bound HWND the coordinates are window-relative
///   and ignored anyway.
/// - `getFrontmostAppInfo()` maps `{id, appName}` -> `{bundleId, appName}` and
///   returns `null` when there is no frontmost app (`:373-376`).
pub struct PlatformInput {
    platform: Arc<Platform>,
}

impl PlatformInput {
    pub fn new(platform: Arc<Platform>) -> Self {
        Self { platform }
    }
}

impl InputSink for PlatformInput {
    fn move_mouse(&self, x: f64, y: f64, _animated: bool) -> Result<(), String> {
        // `:365` — the `_animated` flag is dropped: the platform interface has no
        // animated move, and `moveAndSettle` always passes `false` anyway.
        self.platform.input.move_mouse(x, y)
    }

    fn key(&self, name: &str, action: KeyAction) -> Result<(), String> {
        self.platform.input.key(name, action)
    }

    fn keys(&self, parts: &[String]) -> Result<(), String> {
        self.platform.input.keys(parts)
    }

    fn mouse_location(&self) -> Result<(f64, f64), String> {
        self.platform.input.mouse_location()
    }

    fn mouse_button(
        &self,
        button: MouseButton,
        _action: crate::computer_use::seams::ButtonAction,
        _click_count: u32,
    ) -> Result<(), String> {
        // `:369-370`.
        self.platform.input.click(0.0, 0.0, button)
    }

    fn mouse_scroll(&self, amount: f64, direction: ScrollDirection) -> Result<(), String> {
        self.platform.input.scroll(amount, direction)
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        self.platform.input.type_text(text)
    }

    fn frontmost_app(
        &self,
    ) -> Result<Option<crate::computer_use::seams::FrontmostAppInfo>, String> {
        Ok(self.platform.apps.get_frontmost_app().map(|info| {
            crate::computer_use::seams::FrontmostAppInfo {
                bundle_id: info.id,
                app_name: info.app_name,
            }
        }))
    }
}









































































































































































































































































































































































































































































































































































 
