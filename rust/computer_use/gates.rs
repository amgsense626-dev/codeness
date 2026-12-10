//! Port of `src/utils/computerUse/gates.ts`.
//!
//! The runtime switchboard for the computer-use surface: one GrowthBook JSON
//! feature (`tengu_malort_pedway`) holds the master enable plus six independent
//! sub-gates plus the coordinate convention. Three behaviours of the legacy
//! file are load-bearing and are reproduced exactly:
//!
//! 1. `readConfig()` **spreads** the fetched value over the defaults
//!    (`gates.ts:26-34`), so a partial JSON like `{"enabled": true}` inherits
//!    the rest rather than yielding `undefined` fields. The generic on
//!    `getDynamicConfig` is a type assertion, not a validator.
//! 2. `getChicagoEnabled()` and `hasRequiredSubscription()` are **hardcoded
//!    `true`** in the shipped fork (`gates.ts:39-45`) — the subscription check
//!    body was replaced by the ant-bypass. Not a Rust simplification: that is
//!    what the spec says.
//! 3. The coordinate mode is **frozen at first read** (`gates.ts:52-59`),
//!    because tool descriptions and click scaling must agree for the lifetime
//!    of a session even if GrowthBook flips mid-turn.

use std::sync::{Mutex, OnceLock};

/// `gates.ts:7-10` — the config shape: the six `CuSubGates` booleans plus
/// `enabled` and `coordinateMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChicagoConfig {
    pub enabled: bool,
    pub pixel_validation: bool,
    pub clipboard_paste_multiline: bool,
    pub mouse_animation: bool,
    pub hide_before_action: bool,
    pub auto_target_display: bool,
    pub clipboard_guard: bool,
    pub coordinate_mode: CoordinateMode,
}

/// `types.ts:81` — `"pixels" | "normalized_0_100"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoordinateMode {
    #[default]
    Pixels,
    Normalized0100,
}

impl CoordinateMode {
    /// The wire string the GrowthBook JSON uses.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pixels => "pixels",
            Self::Normalized0100 => "normalized_0_100",
        }
    }

    /// Parse a GrowthBook `coordinateMode` value. Legacy has no validator, so
    /// an unrecognised string would flow through as whatever the provider
    /// returned; the only values with a defined meaning are the two wire
    /// strings, so anything else falls back to the default (`gates.ts:20`).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pixels" => Some(Self::Pixels),
            "normalized_0_100" => Some(Self::Normalized0100),
            _ => None,
        }
    }
}

/// `gates.ts:12-21`.
pub const DEFAULTS: ChicagoConfig = ChicagoConfig {
    enabled: true,
    pixel_validation: false,
    clipboard_paste_multiline: true,
    mouse_animation: true,
    hide_before_action: true,
    auto_target_display: true,
    clipboard_guard: true,
    coordinate_mode: CoordinateMode::Pixels,
};

/// The six kill switches a caller consumes (`CuSubGates`, `types.ts:87-119`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CuSubGates {
    /// 9×9 exact-byte staleness guard before click.
    pub pixel_validation: bool,
    /// Route multi-line `type` through the clipboard fast path.
    pub clipboard_paste_multiline: bool,
    /// Ease-out-cubic mouse glide instead of teleport.
    pub mouse_animation: bool,
    /// Pre-action hide + defocus sequence.
    pub hide_before_action: bool,
    /// Auto-resolve the target display before each screenshot.
    pub auto_target_display: bool,
    /// Stash+clear the clipboard while a tier-"click" app is frontmost.
    pub clipboard_guard: bool,
}

impl CuSubGates {
    /// `ALL_SUB_GATES_ON` (`subGates.ts:3-10`).
    pub const ALL_ON: CuSubGates = CuSubGates {
        pixel_validation: true,
        clipboard_paste_multiline: true,
        mouse_animation: true,
        hide_before_action: true,
        auto_target_display: true,
        clipboard_guard: true,
    };

    /// `ALL_SUB_GATES_OFF` (`subGates.ts:12-19`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const ALL_OFF: CuSubGates = CuSubGates {
        pixel_validation: false,
        clipboard_paste_multiline: false,
        mouse_animation: false,
        hide_before_action: false,
        auto_target_display: false,
        clipboard_guard: false,
    };
}

impl ChicagoConfig {
    pub fn sub_gates(&self) -> CuSubGates {
        CuSubGates {
            pixel_validation: self.pixel_validation,
            clipboard_paste_multiline: self.clipboard_paste_multiline,
            mouse_animation: self.mouse_animation,
            hide_before_action: self.hide_before_action,
            auto_target_display: self.auto_target_display,
            clipboard_guard: self.clipboard_guard,
        }
    }
}

/// The GrowthBook read, injected.
///
/// Legacy goes through
/// `getDynamicConfig_CACHED_MAY_BE_STALE('tengu_malort_pedway', DEFAULTS)`
/// (`gates.ts:29-32`), which is a synchronous disk-cache read. Rust has no
/// GrowthBook client in-tree yet (the analytics lane's
/// `is_sink_killed(sink, cached_config)` is the only cached-config consumer),
/// so this seam is how the real value gets wired: `main.rs` supplies a
/// provider that reads the same cached feature JSON, and the default provider
/// returns `None`, which means "no cached value" → pure defaults.
pub trait ConfigProvider: Send + Sync {
    /// The cached `tengu_malort_pedway` object, or `None` when absent.
    fn feature(&self) -> Option<serde_json::Value>;
}

struct NoConfig;

impl ConfigProvider for NoConfig {
    fn feature(&self) -> Option<serde_json::Value> {
        None
    }
}

fn provider_slot() -> &'static Mutex<Box<dyn ConfigProvider>> {
    static PROVIDER: OnceLock<Mutex<Box<dyn ConfigProvider>>> = OnceLock::new();
    PROVIDER.get_or_init(|| Mutex::new(Box::new(NoConfig)))
}

/// Install the GrowthBook-backed provider. Wiring point for `main.rs`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_config_provider(provider: impl ConfigProvider + 'static) {
    let mut slot = provider_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Box::new(provider);
}

/// Drop the provider and un-freeze the coordinate mode. Test teardown only —
/// legacy has no equivalent because its process is per-test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reset_for_tests() {
    set_config_provider(NoConfig);
    let mut frozen = frozen_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *frozen = None;
}

/// `gates.ts:26-34` — defaults, overridden by whatever fields the cached JSON
/// actually contains. Unknown keys are ignored; a missing/garbage value for a
/// known key leaves the default (legacy would set `undefined`, which the
/// boolean consumers treat as falsy — see [`merge_partial`]'s handling note).
pub fn read_config() -> ChicagoConfig {
    let feature = {
        let slot = provider_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.feature()
    };
    merge_partial(DEFAULTS, feature.as_ref())
}

fn merge_partial(base: ChicagoConfig, over: Option<&serde_json::Value>) -> ChicagoConfig {
    let Some(value) = over else { return base };
    // `{...DEFAULTS, ...partial}` — a non-object spread (array, string, number)
    // contributes its own enumerable properties, which for anything but a plain
    // object is nothing observable. Only object keys merge.
    let Some(map) = value.as_object() else {
        return base;
    };
    let mut out = base;
    if let Some(v) = map.get("enabled").and_then(|v| v.as_bool()) {
        out.enabled = v;
    }
    if let Some(v) = map.get("pixelValidation").and_then(|v| v.as_bool()) {
        out.pixel_validation = v;
    }
    if let Some(v) = map.get("clipboardPasteMultiline").and_then(|v| v.as_bool()) {
        out.clipboard_paste_multiline = v;
    }
    if let Some(v) = map.get("mouseAnimation").and_then(|v| v.as_bool()) {
        out.mouse_animation = v;
    }
    if let Some(v) = map.get("hideBeforeAction").and_then(|v| v.as_bool()) {
        out.hide_before_action = v;
    }
    if let Some(v) = map.get("autoTargetDisplay").and_then(|v| v.as_bool()) {
        out.auto_target_display = v;
    }
    if let Some(v) = map.get("clipboardGuard").and_then(|v| v.as_bool()) {
        out.clipboard_guard = v;
    }
    if let Some(v) = map
        .get("coordinateMode")
        .and_then(|v| v.as_str())
        .and_then(CoordinateMode::parse)
    {
        out.coordinate_mode = v;
    }
    out
}

/// `gates.ts:39-41` — hardcoded `true`. The Max/Pro gate was replaced by the
/// ant bypass; dogfooding continues regardless of subscription tier.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_required_subscription() -> bool {
    true
}

/// `gates.ts:43-45` — the whole function body is `return true`.
pub fn get_chicago_enabled() -> bool {
    true
}

/// `gates.ts:47-50` — sub-gates, i.e. the config minus `enabled` and
/// `coordinateMode`.
pub fn get_chicago_sub_gates() -> CuSubGates {
    read_config().sub_gates()
}

fn frozen_slot() -> &'static Mutex<Option<CoordinateMode>> {
    static FROZEN: OnceLock<Mutex<Option<CoordinateMode>>> = OnceLock::new();
    FROZEN.get_or_init(|| Mutex::new(None))
}

/// `gates.ts:52-59` — read once, then frozen for the process lifetime.
///
/// A live read here would let a mid-session GrowthBook flip tell the model
/// "pixels" while transforming clicks as normalized, because `setup.ts` builds
/// tool descriptions and `executor.ts` scales coordinates off the same value.
pub fn get_chicago_coordinate_mode() -> CoordinateMode {
    let mut frozen = frozen_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(mode) = *frozen {
        return mode;
    }
    let mode = read_config().coordinate_mode;
    *frozen = Some(mode);
    mode
}




























































































































































































































































































































































 
