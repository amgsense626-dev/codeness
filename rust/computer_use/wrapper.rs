//! Port of `src/utils/computerUse/wrapper.tsx` — the computer-use call
//! dispatcher.
//!
//! `wrapper.tsx` is the CLI host half of the in-process CU MCP server. Its
//! `.call()` override is spread onto every `mcp__computer-use__*` tool, and the
//! dispatcher it builds (`bindSessionContext` in `@ant/computer-use-mcp`'s
//! `mcpServer.ts`) runs the **async lock gate** before each tool call. That gate
//! is the *only* production acquirer of the cross-session CU lock: it awaits
//! [`checkCuLock`](SessionContext::check_cu_lock) and, on `holder: undefined` +
//! a non-deferring tool, awaits [`acquireCuLock`](SessionContext::acquire_cu_lock),
//! which is exactly where `tryAcquireComputerUseLock` runs.
//!
//! Two behaviours this file owns end to end:
//!
//! 1. **The lock acquire** (`wrapper.tsx:181-226` → `mcpServer.ts:142-184`), and
//!    the enter side effects on a *fresh* acquire: register the global Escape
//!    hotkey (`registerEscHotkey`, `wrapper.tsx:217`) and fire the
//!    `computer_use_enter` OS notification (`wrapper.tsx:221-224`).
//! 2. **The `hiddenDuringTurn` producer** (`wrapper.tsx:101-115`, `onAppsHidden`)
//!    — the set `cleanup::cleanup_computer_use_after_turn` later unhides
//!    (`cleanup.ts:38-58`).
//!
//! ## Fetch vs build — the JS spreading trap
//!
//! `getSessionId()`, `logForDebugging`, `registerEscHotkey`, the app-state
//! accessors and the OS-notification sink are all reached through host-supplied
//! *callables*, never eager reads. JS spreads references (so its module-level
//! captures stay live); Rust builds eagerly, mirroring legacy's live reads would
//! freeze them. So every one of these is stored as an `Arc<dyn Fn>` / trait
//! handle and *called* at the site legacy calls it.
//!
//! ## What is deliberately not ported
//!
//! - The React in-CLI rendering (`ComputerUseApproval`, `toolRendering.tsx`).
//!   The TUI is rebuilt with ratatui, so the approval is raised through the
//!   existing ratatui prompt seam ([`crate::tty::request_approval`]) rather than
//!   an Ink tree. [`tty_permission_handler`] is the production
//!   `onPermissionRequest` (`wrapper.tsx:84`): it asks the human, maps a yes to
//!   the resolved grants and a no / dismissal / headless `Ok(None)` to
//!   [`permission_fallback`] (the fail-safe *values* `runPermissionDialog`
//!   returns, `wrapper.tsx:296-306`).
//! - The grant/deny merge back into session state is ported:
//!   [`merge_permission_response`] (`mcpServer.ts:58-77`, dedupe on bundleId +
//!   truthy-only flag spread) feeds [`SessionContext::on_allowed_apps_changed`]
//!   (`wrapper.tsx:86-100`), the production writer into
//!   [`ComputerUseMcpState::allowed_apps`]. With no handler wired the package's
//!   no-handler error still fires (`toolCalls.ts:855-860`), and an empty
//!   allowlist still fails `screenshot` closed (`allowlist_empty`).
//!
//! The package core *after* the gate is ported: [`WrapperDispatcher`] builds
//! [`CuDispatchOverrides`] fresh from [`ComputerUseMcpState`] (`mcpServer.ts:186-231`),
//! calls [`crate::computer_use::dispatch::dispatch_tool_call`], and stashes the
//! returned screenshot blob for the next call (`:241-246`).

use std::sync::{Arc, Mutex, OnceLock};

use crate::computer_use::cleanup::{CleanupContext, OsNotification, UNHIDE_TIMEOUT_MS};
use crate::computer_use::drain::{PumpState, process_pump};
use crate::computer_use::esc_hotkey::EscHotkey;
use crate::computer_use::gates::{CoordinateMode, CuSubGates, get_chicago_sub_gates};
use crate::computer_use::lock::{AcquireResult, CheckResult, LockHandle};
use crate::computer_use::seams::host::UnsupportedHost;
use crate::computer_use::seams::{
    ComputerUseHost, NativeSurface, RealSleep, ScreenshotResult, Sleep,
};

// ---------------------------------------------------------------------------
// Count-true / default data
// ---------------------------------------------------------------------------

/// `types.ts:58-71` + `DEFAULT_GRANT_FLAGS` (`types.ts:69-73`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CuGrantFlags {
    pub clipboard_read: bool,
    pub clipboard_write: bool,
    pub system_key_combos: bool,
}

impl CuGrantFlags {
    /// `DEFAULT_GRANT_FLAGS` — every flag false.
    pub const DEFAULT: Self = Self {
        clipboard_read: false,
        clipboard_write: false,
        system_key_combos: false,
    };
}

/// `CuAppPermTier` (`types.ts:39-45`). `None` on a [`GrantedApp`] is legacy's
/// back-compat `"full"` for grants persisted before the tiered model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CuAppPermTier {
    Read,
    Click,
    Full,
}

impl CuAppPermTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Click => "click",
            Self::Full => "full",
        }
    }
}

// ---------------------------------------------------------------------------
// Tier assignment (`deniedApps.ts`)
// ---------------------------------------------------------------------------
//
// `getDefaultTierForApp` assigns a restricted tier at grant time; the tier gate
// in `dispatch.rs` enforces it. Three categories land at a restricted tier
// instead of `"full"` (`deniedApps.ts:1-15`):
//
//   - **browser** → `"read"` — visible in screenshots, NO interaction.
//   - **terminal** → `"click"` — visible + clickable, NO typing. Terminals plus
//     every IDE with an integrated terminal.
//   - **trading** → `"read"` — same restrictions as browsers, no alternative
//     tool route.
//
// Uncategorized apps default to `"full"`. Identification is two-layered: the
// bundle-id sets first (exact), then the lowercase display-name substrings
// (cross-platform fallback, catches unresolved requests).

/// `DeniedCategory` (`deniedApps.ts:34`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeniedCategory {
    Browser,
    Terminal,
    Trading,
}

/// `categoryToTier` (`deniedApps.ts:45-51`). Not bijective — `Browser` and
/// `Trading` both map to `"read"`, so copy that differs by category (the
/// browser-only "use Claude-in-Chrome" hint) must check the category.
pub fn category_to_tier(category: Option<DeniedCategory>) -> CuAppPermTier {
    match category {
        Some(DeniedCategory::Browser) | Some(DeniedCategory::Trading) => CuAppPermTier::Read,
        Some(DeniedCategory::Terminal) => CuAppPermTier::Click,
        None => CuAppPermTier::Full,
    }
}

// ─── Bundle-ID deny sets (macOS) ─────────────────────────────────────────

/// `BROWSER_BUNDLE_IDS` (`deniedApps.ts:55-94`).
const BROWSER_BUNDLE_IDS: &[&str] = &[
    // Apple
    "com.apple.Safari",
    "com.apple.SafariTechnologyPreview",
    // Google
    "com.google.Chrome",
    "com.google.Chrome.beta",
    "com.google.Chrome.dev",
    "com.google.Chrome.canary",
    // Microsoft
    "com.microsoft.edgemac",
    "com.microsoft.edgemac.Beta",
    "com.microsoft.edgemac.Dev",
    "com.microsoft.edgemac.Canary",
    // Mozilla
    "org.mozilla.firefox",
    "org.mozilla.firefoxdeveloperedition",
    "org.mozilla.nightly",
    // Chromium-based
    "org.chromium.Chromium",
    "com.brave.Browser",
    "com.brave.Browser.beta",
    "com.brave.Browser.nightly",
    "com.operasoftware.Opera",
    "com.operasoftware.OperaGX",
    "com.operasoftware.OperaDeveloper",
    "com.vivaldi.Vivaldi",
    // The Browser Company
    "company.thebrowser.Browser", // Arc
    "company.thebrowser.dia",     // Dia (agentic)
    // Privacy-focused
    "org.torproject.torbrowser",
    "com.duckduckgo.macos.browser",
    "ru.yandex.desktop.yandex-browser",
    // Agentic / AI browsers
    "ai.perplexity.comet",
    "com.sigmaos.sigmaos.macos", // SigmaOS
    // Webkit-based misc
    "com.kagi.kagimacOS", // Orion
];

/// `TERMINAL_BUNDLE_IDS` (`deniedApps.ts:102-163`) — terminals + every IDE with
/// an integrated terminal (we cannot tell "type in the editor" from "type in
/// the terminal" via screenshot+click) + AppleScript execution surfaces.
const TERMINAL_BUNDLE_IDS: &[&str] = &[
    // Dedicated terminals
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "dev.warp.Warp-Stable",
    "dev.warp.Warp-Beta",
    "com.github.wez.wezterm",
    "org.alacritty",
    "io.alacritty", // pre-v0.11.0 name — kept for legacy installs
    "net.kovidgoyal.kitty",
    "co.zeit.hyper",
    "com.mitchellh.ghostty",
    "org.tabby",
    "com.termius-dmg.mac", // Termius
    // VS Code family
    "com.microsoft.VSCode",
    "com.microsoft.VSCodeInsiders",
    "com.vscodium",
    "com.todesktop.230313mzl4w4u92", // Cursor
    "com.exafunction.windsurf",      // Windsurf / Codeium
    "dev.zed.Zed",
    "dev.zed.Zed-Preview",
    // JetBrains family (all have integrated terminals)
    "com.jetbrains.intellij",
    "com.jetbrains.intellij.ce",
    "com.jetbrains.pycharm",
    "com.jetbrains.pycharm.ce",
    "com.jetbrains.WebStorm",
    "com.jetbrains.CLion",
    "com.jetbrains.goland",
    "com.jetbrains.rubymine",
    "com.jetbrains.PhpStorm",
    "com.jetbrains.datagrip",
    "com.jetbrains.rider",
    "com.jetbrains.AppCode",
    "com.jetbrains.rustrover",
    "com.jetbrains.fleet",
    "com.google.android.studio", // Android Studio (JetBrains-based)
    // Other IDEs. GitKraken has an integrated terminal panel; listing it also
    // keeps the "kraken" trading-substring from miscategorizing it — the
    // bundle-id check runs first (`deniedApps.ts:143`).
    "com.axosoft.gitkraken",
    "com.sublimetext.4",
    "com.sublimetext.3",
    "org.vim.MacVim",
    "com.neovim.neovim",
    "org.gnu.Emacs",
    // Xcode: at tier "click" Interface Builder and simulator taps (both plain
    // clicks) still work while the integrated terminal is blocked from
    // keyboard input (`deniedApps.ts:149-152`).
    "com.apple.dt.Xcode",
    "org.eclipse.platform.ide",
    "org.netbeans.ide",
    "com.microsoft.visual-studio",
    // AppleScript/automation execution surfaces — type(script) → key("cmd+r")
    // runs arbitrary code (`deniedApps.ts:156-162`).
    "com.apple.ScriptEditor2",
    "com.apple.Automator",
    "com.apple.shortcuts",
];

/// `TRADING_BUNDLE_IDS` (`deniedApps.ts:178-203`) — granted at tier `"read"` so
/// the agent can see balances and prices but cannot click into an order,
/// transfer, or IB chat. Budgeting/accounting apps are deliberately absent.
const TRADING_BUNDLE_IDS: &[&str] = &[
    // Trading
    "com.webull.desktop.v1",
    "com.webull.trade.mac.v1",
    "com.tastytrade.desktop",
    "com.tradingview.tradingviewapp.desktop",
    "com.fidelity.activetrader",
    "com.fmr.activetrader", // legacy
    // Interactive Brokers TWS — install4j wrapper
    "com.install4j.5889-6375-8446-2021",
    // Crypto
    "com.binance.BinanceDesktop",
    "com.electron.exodus",
    "org.pythonmac.unspecified.Electrum",
    "com.ledger.live",
    "io.trezor.TrezorSuite",
];

// ─── Policy-deny (not a tier — cannot be granted at all) ─────────────────

/// `POLICY_DENIED_BUNDLE_IDS` (`deniedApps.ts:215-243`) — streaming / ebook /
/// music apps auto-denied before the approval dialog; no tier can be granted.
const POLICY_DENIED_BUNDLE_IDS: &[&str] = &[
    // Apple built-ins
    "com.apple.TV",
    "com.apple.Music",
    "com.apple.iBooksX",
    "com.apple.podcasts",
    // Music
    "com.spotify.client",
    "com.amazon.music",
    "com.tidal.desktop",
    "com.deezer.deezer-desktop",
    "com.pandora.desktop",
    "com.electron.pocket-casts",
    "au.com.shiftyjelly.PocketCasts",
    // Video
    "tv.plex.desktop",
    "tv.plex.htpc",
    "tv.plex.plexamp",
    "com.amazon.aiv.AIVApp", // Prime Video
    // Ebooks
    "net.kovidgoyal.calibre",
    "com.amazon.Kindle",
    "com.amazon.Lassen",
    "com.kobo.desktop.Kobo",
];

/// `POLICY_DENIED_NAME_SUBSTRINGS` (`deniedApps.ts:245-289`).
const POLICY_DENIED_NAME_SUBSTRINGS: &[&str] = &[
    // Video streaming. "plex" is too generic (matches "Perplexity"); covered by
    // the tv.plex.* bundle ids instead (`deniedApps.ts:254-255`).
    "netflix",
    "disney+",
    "hulu",
    "prime video",
    "apple tv",
    "peacock",
    "paramount+",
    "tubi",
    "crunchyroll",
    "vudu",
    // E-readers / audiobooks
    "kindle",
    "apple books",
    "kobo",
    "play books",
    "calibre",
    "libby",
    "readium",
    "audible",
    "libro.fm",
    "speechify",
    // Music
    "spotify",
    "apple music",
    "amazon music",
    "youtube music",
    "tidal",
    "deezer",
    "pandora",
    "pocket casts",
    // Publisher / social apps
    "naver",
    "reddit",
    "sony music",
    "vegas pro",
    "pitchfork",
    "economist",
    "nytimes",
];

/// `isPolicyDenied` (`deniedApps.ts:297-307`). Unlike the per-user deny list
/// (a Settings page this port does not have), this is baked into the build.
pub fn is_policy_denied(bundle_id: Option<&str>, display_name: &str) -> bool {
    if let Some(bundle_id) = bundle_id
        && POLICY_DENIED_BUNDLE_IDS.contains(&bundle_id)
    {
        return true;
    }
    let lower = display_name.to_lowercase();
    POLICY_DENIED_NAME_SUBSTRINGS
        .iter()
        .any(|sub| lower.contains(sub))
}

/// `getDeniedCategory` (`deniedApps.ts:309-314`).
pub fn get_denied_category(bundle_id: &str) -> Option<DeniedCategory> {
    if BROWSER_BUNDLE_IDS.contains(&bundle_id) {
        return Some(DeniedCategory::Browser);
    }
    if TERMINAL_BUNDLE_IDS.contains(&bundle_id) {
        return Some(DeniedCategory::Terminal);
    }
    if TRADING_BUNDLE_IDS.contains(&bundle_id) {
        return Some(DeniedCategory::Trading);
    }
    None
}

/// `BROWSER_NAME_SUBSTRINGS` (`deniedApps.ts:327-350`).
const BROWSER_NAME_SUBSTRINGS: &[&str] = &[
    "safari",
    "chrome",
    "firefox",
    "microsoft edge",
    "brave",
    "opera",
    "vivaldi",
    "chromium",
    // Arc/Dia's canonical names are too short for substring matching
    // ("Arcade", "Diagram"); the "... browser" forms catch natural-language
    // phrasings only (`deniedApps.ts:336-339`).
    "arc browser",
    "tor browser",
    "duckduckgo",
    "yandex",
    "orion browser",
    // Agentic / AI browsers
    "comet",
    "sigmaos",
    "dia browser",
];

/// `TERMINAL_NAME_SUBSTRINGS` (`deniedApps.ts:352-410`). "warp" and "hyper" are
/// too generic for substring matching — bundle id only (`:367-370`); "shortcuts"
/// likewise (`:362-364`).
const TERMINAL_NAME_SUBSTRINGS: &[&str] = &[
    // Terminals
    "terminal", // Terminal, Windows Terminal (iTerm has its own entry)
    "iterm",
    "wezterm",
    "alacritty",
    "kitty",
    "ghostty",
    "tabby",
    "termius",
    // AppleScript runners
    "script editor",
    "automator",
    // Windows shells — activate when the darwin gate lifts
    "powershell",
    "cmd.exe",
    "command prompt",
    "git bash",
    "conemu",
    "cmder",
    // IDEs (VS Code family)
    "visual studio code",
    "visual studio",
    "vscode",
    "vs code",
    "vscodium",
    "cursor",
    "windsurf",
    // JetBrains family (Zed is bundle-id only — "Zed" is too short, `:386-387`)
    "intellij",
    "pycharm",
    "webstorm",
    "clion",
    "goland",
    "rubymine",
    "phpstorm",
    "datagrip",
    "rider",
    "appcode",
    "rustrover",
    "fleet",
    "android studio",
    // Other IDEs
    "sublime text",
    "macvim",
    "neovim",
    "emacs",
    "xcode",
    "eclipse",
    "netbeans",
];

/// `TRADING_NAME_SUBSTRINGS` (`deniedApps.ts:412-481`). Proper nouns only —
/// generic names (IG, Delta, HTX) are skipped (`:413-416`).
const TRADING_NAME_SUBSTRINGS: &[&str] = &[
    // Trading — brokerage apps
    "bloomberg",
    "ameritrade",
    "thinkorswim",
    "schwab",
    "fidelity",
    "e*trade",
    "interactive brokers",
    "trader workstation",
    "tradestation",
    "webull",
    "robinhood",
    "tastytrade",
    "ninjatrader",
    "tradingview",
    "moomoo",
    "tradezero",
    "prorealtime",
    "plus500",
    "saxotrader",
    "oanda",
    "metatrader",
    "forex.com",
    "avaoptions",
    "ctrader",
    "jforex",
    "iq option",
    "olymp trade",
    "binomo",
    "pocket option",
    "raceoption",
    "expertoption",
    "quotex",
    "naga",
    "morgan stanley",
    "ubs neo",
    "eikon", // Thomson Reuters / LSEG Workspace
    // Crypto — exchanges, wallets, portfolio trackers. "gate.io" and "exodus"
    // are too generic; bundle ids only (`:459-466`).
    "coinbase",
    "kraken",
    "binance",
    "okx",
    "bybit",
    "phemex",
    "stormgain",
    "crypto.com",
    "electrum",
    "ledger live",
    "trezor",
    "guarda",
    "atomic wallet",
    "bitpay",
    "bisq",
    "koinly",
    "cointracker",
    "blockfi",
    "stripe cli",
    // Crypto games / metaverse (same trade-execution risk model)
    "decentraland",
    "axie infinity",
    "gods unchained",
];

/// `getDeniedCategoryByDisplayName` (`deniedApps.ts:491-508`). Trading first —
/// a proper-noun-only set, so "Bloomberg Terminal" categorizes as trading and
/// not terminal.
pub fn get_denied_category_by_display_name(name: &str) -> Option<DeniedCategory> {
    let lower = name.to_lowercase();
    if TRADING_NAME_SUBSTRINGS
        .iter()
        .any(|sub| lower.contains(sub))
    {
        return Some(DeniedCategory::Trading);
    }
    if BROWSER_NAME_SUBSTRINGS
        .iter()
        .any(|sub| lower.contains(sub))
    {
        return Some(DeniedCategory::Browser);
    }
    if TERMINAL_NAME_SUBSTRINGS
        .iter()
        .any(|sub| lower.contains(sub))
    {
        return Some(DeniedCategory::Terminal);
    }
    None
}

/// `getDeniedCategoryForApp` (`deniedApps.ts:518-527`) — bundle id first
/// (exact, fast), then the display-name fallback. `bundle_id` is `None` for an
/// unresolved request (the app is not installed).
pub fn get_denied_category_for_app(
    bundle_id: Option<&str>,
    display_name: &str,
) -> Option<DeniedCategory> {
    if let Some(bundle_id) = bundle_id
        && let Some(category) = get_denied_category(bundle_id)
    {
        return Some(category);
    }
    get_denied_category_by_display_name(display_name)
}

/// `getDefaultTierForApp` (`deniedApps.ts:537-542`) — browsers → `"read"`,
/// terminals/IDEs → `"click"`, everything else → `"full"`.
pub fn get_default_tier_for_app(bundle_id: Option<&str>, display_name: &str) -> CuAppPermTier {
    category_to_tier(get_denied_category_for_app(bundle_id, display_name))
}

/// `AppGrant` (`types.ts:47-55`) — one session allowlist entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantedApp {
    pub bundle_id: String,
    pub display_name: String,
    /// Epoch ms. For the Settings-page display ("Granted 3m ago").
    pub granted_at: u64,
    /// `None` → `"full"`.
    pub tier: Option<CuAppPermTier>,
}

impl GrantedApp {
    /// The shape a caller that only has a bundle id can build honestly.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(bundle_id: impl Into<String>, display_name: impl Into<String>) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            display_name: display_name.into(),
            granted_at: 0,
            tier: None,
        }
    }
}

/// `DEFAULT_LOCK_HELD_MESSAGE` (`mcpServer.ts:46-48`). Used by
/// `bindSessionContext` only when the ctx supplies no `formatLockHeldMessage`;
/// [`SessionContext`] always installs `formatLockHeld` (`wrapper.tsx:227`), so
/// this is the fallback seen only by a ctx built without one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_LOCK_HELD_MESSAGE: &str = "Another Claude session is currently using the computer. Wait for that session to finish, or find a non-computer-use approach.";

/// `formatLockHeld` (`wrapper.tsx:56-58`).
pub fn format_lock_held(holder: &str) -> String {
    format!(
        "Computer use is in use by another Claude session ({}…). Wait for that session to finish or run /exit there.",
        holder.chars().take(8).collect::<String>()
    )
}

// ---------------------------------------------------------------------------
// The CU app-state slice (legacy `AppState.computerUseMcpState`)
// ---------------------------------------------------------------------------

/// The CU slice of `AppState` (`wrapper.tsx:62-175` reads
/// `getAppState().computerUseMcpState`). The full `AppState` lives in the
/// session lane; this models the fields `wrapper.tsx` reads or writes:
/// `allowed_apps` / `grant_flags` / the display fields feed
/// [`CuDispatchOverrides`], and `hidden_during_turn` feeds `cleanup.ts`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComputerUseMcpState {
    pub allowed_apps: Vec<GrantedApp>,
    pub grant_flags: CuGrantFlags,
    pub selected_display_id: Option<i64>,
    pub display_pinned_by_model: bool,
    pub display_resolved_for_apps: Option<String>,
    /// `wrapper.tsx:105-111` — the hidden set. `Vec` mirrors the JS `Set`'s
    /// insertion order and membership without a hash; the sets are tiny.
    pub hidden_during_turn: Vec<String>,
}

impl Default for CuGrantFlags {
    fn default() -> Self {
        Self::DEFAULT
    }
}

// ---------------------------------------------------------------------------
// Host-supplied callables (the live reads legacy spreads)
// ---------------------------------------------------------------------------

/// The ctx callables `wrapper.tsx` builds that are *pure* host reads. The esc
/// hotkey and its run-loop pump are not here — legacy's `registerEscHotkey` hides
/// those behind module state, so [`SessionContext`] owns the [`EscHotkey`] and
/// the surface/pump it registers against directly.
pub struct HostHooks {
    /// `getSessionId()` (`wrapper.tsx:190`, `bootstrap/state.ts`).
    pub session_id: Arc<dyn Fn() -> String + Send + Sync>,
    /// `logForDebugging` (`wrapper.tsx:218,259`, `utils/debug.ts`).
    pub log_debug: Arc<dyn Fn(&str) + Send + Sync>,
    /// `sendOSNotification` (`wrapper.tsx:221`) — the enter notice. `None` models
    /// the optional `?.` (a session with no notification sink).
    pub send_os_notification: Option<Arc<dyn Fn(CuNotification) + Send + Sync>>,
}

/// The notification shape `wrapper.tsx:221-224` sends — `message` +
/// `notificationType`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CuNotification {
    pub message: String,
    pub notification_type: &'static str,
}

impl HostHooks {
    /// The pure-read defaults over the real process: session id from
    /// [`crate::computer_use::session_id`], the debug channel from
    /// [`crate::computer_use::log_debug`], and no OS-notification sink yet (the
    /// notification lane is unported — a `None` sink is the honest state, not a
    /// stub: legacy's `?.` means a session may legitimately have none).
    pub fn production() -> Self {
        Self {
            session_id: Arc::new(crate::computer_use::session_id),
            log_debug: Arc::new(crate::computer_use::log_debug),
            send_os_notification: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Lock environment (the async acquire primitive)
// ---------------------------------------------------------------------------

/// The lock primitive the gate awaits. Legacy's `checkCuLock` / `acquireCuLock`
/// (`wrapper.tsx:181-226`) call `checkComputerUseLock` / `tryAcquireComputerUseLock`
/// (`computerUseLock.ts`) — the O_EXCL file lock. Tests inject a handle over a
/// temp root so no real file lock is ever created.
pub trait CuLockEnv: Send + Sync {
    /// `checkComputerUseLock()` (`computerUseLock.ts:110`).
    fn check(&self) -> CheckResult;
    /// `tryAcquireComputerUseLock()` (`computerUseLock.ts:148`).
    fn try_acquire(&self) -> Result<AcquireResult, String>;
    /// `isLockHeldLocally()` — the handle's local flag, shared with `cleanup`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn is_held_locally(&self) -> bool;
}

impl CuLockEnv for LockHandle {
    fn check(&self) -> CheckResult {
        LockHandle::check(self)
    }
    fn try_acquire(&self) -> Result<AcquireResult, String> {
        LockHandle::try_acquire(self)
    }
    fn is_held_locally(&self) -> bool {
        LockHandle::is_lock_held_locally(self)
    }
}

/// A [`CuLockEnv`] over the process-global handle — what production wires
/// (`mcpServer.ts`'s CLI host). Delegates to `computer_use::lock`'s
/// process-global surface, the same handle `cleanup` releases, so acquire and
/// release are the same lock instance by construction.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessLockEnv;

impl CuLockEnv for ProcessLockEnv {
    fn check(&self) -> CheckResult {
        crate::computer_use::lock::check_computer_use_lock()
    }
    fn try_acquire(&self) -> Result<AcquireResult, String> {
        crate::computer_use::lock::try_acquire_computer_use_lock()
    }
    fn is_held_locally(&self) -> bool {
        crate::computer_use::lock::is_lock_held_locally()
    }
}

// ---------------------------------------------------------------------------
// The session context (`ComputerUseSessionContext`)
// ---------------------------------------------------------------------------

/// The ctx `buildSessionContext` returns (`wrapper.tsx:59-229`). Only the fields
/// this file's behaviours need are modelled; the getters feed the (unported)
/// package core and are kept so the shape is faithful and the wiring is one line.
pub struct SessionContext {
    /// `checkCuLock` (`wrapper.tsx:181-200`) — the async check.
    pub cu_lock: Arc<dyn CuLockEnv>,
    /// The app-state slice.
    pub app_state: Arc<Mutex<ComputerUseMcpState>>,
    /// The pure-read host callables.
    pub hooks: HostHooks,
    /// The escaped-hotkey singleton (`wrapper.tsx:217` `registerEscHotkey`).
    /// The *same* instance is later unregistered by `cleanup` (`cleanup.ts:70`),
    /// so the acquire and the release share one registration record.
    pub esc: Arc<EscHotkey>,
    /// The native surface the esc hotkey registers against (its
    /// `registerEscape`, `escHotkey.ts:30`).
    pub surface: Arc<dyn NativeSurface>,
    /// The run-loop pump the esc registration retains (`escHotkey.ts:34`).
    pub pump: Arc<PumpState>,
    /// `process.platform === 'darwin'` — the esc hotkey is darwin-only.
    pub is_darwin: bool,
    /// `abortController.abort()` (`wrapper.tsx:219`) — the Escape callback.
    pub on_escape: Arc<dyn Fn() + Send + Sync>,
    /// `tuc().sendOSNotification?.({...})` target (`wrapper.tsx:221`).
    /// Production = the hooks' sink; tests = a recorder.
    pub os_notification: Option<Arc<dyn Fn(CuNotification) + Send + Sync>>,
    /// `onPermissionRequest` (`wrapper.tsx:84`) — the approval handler seam.
    /// `None` keeps the package's no-handler error (`toolCalls.ts:855-860`);
    /// production wires [`tty_permission_handler`], tests a scripted responder.
    pub on_permission_request: Option<CuPermissionHandler>,
    /// `session.cuClipboardStash` (`types.ts:321-324`, `toolCalls.ts:364-367`)
    /// — the clipboardGuard stash cell. Session-scoped, not module-level, so a
    /// host turn-end restore can read it without reaching back into the
    /// dispatch table. `None` = no stash held.
    pub clipboard_stash: Mutex<Option<String>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionContext {
    /// A context over every injectable piece. The general constructor.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        cu_lock: Arc<dyn CuLockEnv>,
        app_state: Arc<Mutex<ComputerUseMcpState>>,
        hooks: HostHooks,
        esc: Arc<EscHotkey>,
        surface: Arc<dyn NativeSurface>,
        pump: Arc<PumpState>,
        is_darwin: bool,
        on_escape: Arc<dyn Fn() + Send + Sync>,
        os_notification: Option<Arc<dyn Fn(CuNotification) + Send + Sync>>,
    ) -> Self {
        Self {
            cu_lock,
            app_state,
            hooks,
            esc,
            surface,
            pump,
            is_darwin,
            on_escape,
            os_notification,
            on_permission_request: None,
            clipboard_stash: Mutex::new(None),
        }
    }

    /// Install the `onPermissionRequest` handler (`wrapper.tsx:84`). The general
    /// constructor leaves it `None` (the package's no-handler error fires);
    /// production wires [`tty_permission_handler`], tests a scripted responder.
    pub fn with_permission_handler(mut self, handler: CuPermissionHandler) -> Self {
        self.on_permission_request = Some(handler);
        self
    }

    /// `onAllowedAppsChanged` (`wrapper.tsx:86-100`) — the production grant
    /// writer. Persists the merged allowlist + flags into the session slice.
    /// Same-bundle-id + same-flag batches no-op so `setAppState` does not churn
    /// (`:90-92`); the `sameApps` check compares bundle ids only, exactly as
    /// legacy does (grantedAt / tier are not part of it).
    pub fn on_allowed_apps_changed(&self, apps: Vec<GrantedApp>, flags: CuGrantFlags) {
        let mut state = self.app_state.lock().unwrap_or_else(|p| p.into_inner());
        let same_apps = state.allowed_apps.len() == apps.len()
            && apps
                .iter()
                .enumerate()
                .all(|(i, app)| state.allowed_apps[i].bundle_id == app.bundle_id);
        let same_flags = state.grant_flags == flags;
        if same_apps && same_flags {
            return;
        }
        state.allowed_apps = apps;
        state.grant_flags = flags;
    }

    /// `overrides.getClipboardStash` (`types.ts:421-428`) — read the session's
    /// clipboardGuard stash. `None` means no stash is held.
    pub fn get_clipboard_stash(&self) -> Option<String> {
        self.clipboard_stash
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `overrides.onClipboardStashChanged` (`types.ts:430-431`) — write the
    /// stash; `None` clears it.
    pub fn on_clipboard_stash_changed(&self, stash: Option<String>) {
        *self
            .clipboard_stash
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = stash;
    }

    /// Production context: the process lock, the real hooks, the process pump,
    /// and no notification sink yet.
    pub fn production(esc: &Arc<EscHotkey>, is_darwin: bool) -> Self {
        static STATE: OnceLock<Arc<Mutex<ComputerUseMcpState>>> = OnceLock::new();
        let app_state =
            Arc::clone(STATE.get_or_init(|| Arc::new(Mutex::new(ComputerUseMcpState::default()))));
        Self {
            cu_lock: Arc::new(ProcessLockEnv),
            app_state,
            hooks: HostHooks::production(),
            esc: Arc::clone(esc),
            // No production `NativeSurface` accessor exists yet (the platform
            // host is built per-executor in the unported tool-call path), so the
            // esc registration's surface is the unsupported-host stand-in: it
            // refuses `register_escape`, which is exactly what a build with no
            // live CU backend should do. The real surface is a wiring argument.
            surface: Arc::new(UnsupportedHost::new()),
            pump: Arc::clone(process_pump()),
            is_darwin,
            on_escape: Arc::new(|| {}),
            os_notification: None,
            on_permission_request: Some(tty_permission_handler()),
            clipboard_stash: Mutex::new(None),
        }
    }

    fn session_id(&self) -> String {
        (self.hooks.session_id)()
    }

    fn notify(&self, n: CuNotification) {
        // Legacy `?.` — a `None` sink is a legitimate no-op, not a stub.
        let sink = self
            .os_notification
            .as_ref()
            .or(self.hooks.send_os_notification.as_ref());
        if let Some(sink) = sink {
            sink(n);
        }
    }

    /// `checkCuLock` (`wrapper.tsx:181-200`). Awaits the check and maps the three
    /// arms to `{holder, isSelf}`: `free` → `{undefined, false}`, `held_by_self`
    /// → `{sessionId, true}`, `blocked` → `{by, false}`.
    pub fn check_cu_lock(&self) -> LockView {
        match self.cu_lock.check() {
            CheckResult::Free => LockView {
                holder: None,
                is_self: false,
            },
            CheckResult::HeldBySelf => LockView {
                holder: Some(self.session_id()),
                is_self: true,
            },
            CheckResult::Blocked { by } => LockView {
                holder: Some(by),
                is_self: false,
            },
        }
    }

    /// `acquireCuLock` (`wrapper.tsx:207-226`).
    ///
    /// - `Blocked` → return the [`format_lock_held`] error (the package throws so
    ///   the tool fails rather than proceeding lock-free, `wrapper.tsx:209-211`).
    /// - `Acquired { fresh: true }` → the enter side effects: register the global
    ///   Escape hotkey (its callback aborts the turn) and fire the
    ///   `computer_use_enter` notice (`wrapper.tsx:212-225`). A re-entrant
    ///   acquire (`fresh: false`) fires neither — the notification would be spam
    ///   (`wrapper.tsx:203-206`).
    pub fn acquire_cu_lock(&self) -> Result<AcquireResult, String> {
        let result = self.cu_lock.try_acquire()?;
        match &result {
            AcquireResult::Blocked { by } => Err(format_lock_held(by)),
            AcquireResult::Acquired { fresh: true } => {
                // `wrapper.tsx:217` — the escape callback aborts the turn.
                let on_escape = Arc::clone(&self.on_escape);
                let log = Arc::clone(&self.hooks.log_debug);
                let esc_registered = self.esc.register(
                    Arc::clone(&self.surface),
                    Arc::clone(&self.pump),
                    self.is_darwin,
                    Arc::new(move || {
                        on_escape();
                        (log)("[cu-esc] user escape, aborting turn");
                    }),
                    |line| crate::computer_use::log_debug(line),
                );
                // `wrapper.tsx:221-224`.
                self.notify(CuNotification {
                    message: if esc_registered {
                        "Claude is using your computer \u{00b7} press Esc to stop".to_owned()
                    } else {
                        "Claude is using your computer \u{00b7} press Ctrl+C to stop".to_owned()
                    },
                    notification_type: "computer_use_enter",
                });
                Ok(result)
            }
            AcquireResult::Acquired { fresh: false } => Ok(result),
        }
    }

    /// `onAppsHidden` (`wrapper.tsx:101-115`) — **the `hiddenDuringTurn`
    /// producer**. Empty ids no-op (`:102`); an all-already-present batch no-ops
    /// (`:106`, so `setAppState` does not churn); otherwise the ids are unioned
    /// into the set preserving insertion order.
    pub fn on_apps_hidden(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut state = self.app_state.lock().unwrap_or_else(|p| p.into_inner());
        let cu = &state;
        if !cu.hidden_during_turn.is_empty()
            && ids
                .iter()
                .all(|id| cu.hidden_during_turn.iter().any(|e| e == id))
        {
            return;
        }
        let mut next = cu.hidden_during_turn.clone();
        for id in ids {
            if !next.iter().any(|e| e == id) {
                next.push(id.clone());
            }
        }
        state.hidden_during_turn = next;
    }

    /// `setAppState(prev => ... computerUseMcpState: { ...cu, hiddenDuringTurn: … })`
    /// — the clear half the cleanup closure drives. Returns the ids that were
    /// hidden, so the test's cleanup closure can mirror the app-state write.
    pub fn clear_hidden_during_turn(&self) {
        let mut state = self.app_state.lock().unwrap_or_else(|p| p.into_inner());
        state.hidden_during_turn.clear();
    }

    /// The current hidden set, cloned.
    pub fn hidden_during_turn(&self) -> Vec<String> {
        self.app_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .hidden_during_turn
            .clone()
    }

    /// Build the `cleanup::CleanupContext` from this session's real inputs: the
    /// hidden set (clone), a clear closure that writes the app-state set back,
    /// the same lock handle the gate acquired, the esc hotkey, and the host.
    ///
    /// `esc` must be the *same* [`EscHotkey`] the acquire registered on. The lock
    /// here must be the *same* handle the gate acquired — clone it in.
    pub fn cleanup_context(
        &self,
        lock: LockHandle,
        esc: Arc<EscHotkey>,
        host: Arc<dyn ComputerUseHost>,
        sleep: Arc<dyn Sleep>,
        is_darwin: bool,
        send_os_notification: Box<dyn FnMut(OsNotification) + Send>,
    ) -> CleanupContext {
        let hidden = self.hidden_during_turn();
        let app_state = Arc::clone(&self.app_state);
        CleanupContext {
            hidden_during_turn: if hidden.is_empty() {
                None
            } else {
                Some(hidden)
            },
            clear_hidden_during_turn: Box::new(move || {
                app_state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .hidden_during_turn
                    .clear();
            }),
            lock,
            esc,
            is_darwin,
            host,
            sleep,
            unhide_timeout_ms: UNHIDE_TIMEOUT_MS,
            send_os_notification,
            log: Box::new(|line| crate::computer_use::log_debug(line)),
        }
    }

    /// Build the context from the **process-global** handle — the production
    /// one-liner. Mirrors legacy reading the process-wide lock singleton in
    /// `cleanup.ts`. Uses [`UnsupportedHost`] and [`RealSleep`] for the OS
    /// effects, exactly as a non-CU host would.
    pub fn process_cleanup_context(
        esc: &Arc<EscHotkey>,
        is_darwin: bool,
        send_os_notification: Box<dyn FnMut(OsNotification) + Send>,
    ) -> CleanupContext {
        let ctx = SessionContext::production(esc, is_darwin);
        ctx.cleanup_context(
            crate::computer_use::lock::process_lock_handle(),
            Arc::clone(esc),
            Arc::new(UnsupportedHost::new()),
            Arc::new(RealSleep),
            is_darwin,
            send_os_notification,
        )
    }

    /// The production one-liner with **no caller-supplied esc**: the acquire
    /// registers on the process-global [`process_esc_hotkey`] and this release
    /// unregisters the *same* instance. The wiring hunk (`main.rs`) is then a
    /// single call:
    /// `wrapper::SessionContext::process_cleanup_context_with_default_esc(...)`.
    pub fn process_cleanup_context_with_default_esc(
        is_darwin: bool,
        send_os_notification: Box<dyn FnMut(OsNotification) + Send>,
    ) -> CleanupContext {
        let esc = process_esc_hotkey();
        Self::process_cleanup_context(&esc, is_darwin, send_os_notification)
    }
}

/// The process-lifetime [`EscHotkey`] singleton (`escHotkey.ts`'s module
/// `registered` flag). One instance per process, shared by every acquire and the
/// per-turn release, so the `register` at acquire and the `unregister` at
/// cleanup act on the same registration record.
pub fn process_esc_hotkey() -> Arc<EscHotkey> {
    static ESC: OnceLock<Arc<EscHotkey>> = OnceLock::new();
    Arc::clone(ESC.get_or_init(|| Arc::new(EscHotkey::new())))
}

/// `checkCuLock`'s return (`wrapper.tsx:185-198` /
/// `types.ts:338`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockView {
    pub holder: Option<String>,
    pub is_self: bool,
}

// ---------------------------------------------------------------------------
// The dispatcher core — the async gate + dispatch
// ---------------------------------------------------------------------------

/// `ComputerUseOverrides` (`types.ts:362-482`) narrowed to the per-call state
/// this port's dispatch table consumes: the session allowlist, the orthogonal
/// grant flags, the selected display, and the screenshot the model last saw.
///
/// Legacy builds this fresh on every call from `ComputerUseSessionContext`
/// getters; [`WrapperDispatcher`] does the same from
/// [`ComputerUseMcpState`] plus its `lastScreenshot` closure cell.
#[derive(Clone)]
pub struct CuDispatchOverrides {
    pub allowed_apps: Vec<GrantedApp>,
    pub grant_flags: CuGrantFlags,
    pub selected_display_id: Option<i64>,
    /// `bindSessionContext`'s closure cell (`mcpServer.ts:98`) — the screenshot
    /// the model's coordinates refer to, shared rather than copied (the blob is
    /// a full JPEG). Explicitly empty on cold start.
    pub last_screenshot: Option<Arc<ScreenshotResult>>,
    /// `wrapPermission` (`mcpServer.ts:210-212`) — the merged grant writer seam.
    /// `None` keeps `request_access`'s no-handler error (`toolCalls.ts:855-860`).
    pub on_permission_request: Option<CuPermissionHandler>,
    /// `CuSubGates` (`types.ts:87-119`), read fresh per call by the binder
    /// (`adapter.getSubGates()`, `toolCalls.ts:3611-3613`). Legacy threads it
    /// beside the overrides; the port carries it here because the dispatch
    /// table takes no adapter parameter. Defaults to ALL_ON.
    pub sub_gates: CuSubGates,
    /// `overrides.getClipboardStash` (`types.ts:321-322`) — reads the session's
    /// clipboardGuard stash. A `None` seam (or a `None` return) means no stash
    /// is held, exactly legacy's absent callback.
    pub get_clipboard_stash: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// `overrides.onClipboardStashChanged` (`types.ts:323-324`) — writes the
    /// stash; `None` clears it. A `None` seam is legacy's absent callback
    /// (no-op), not an error.
    pub on_clipboard_stash_changed: Option<Arc<dyn Fn(Option<String>) + Send + Sync>>,
    /// `overrides.userDeniedBundleIds` (`types.ts:362-482`, filled by
    /// `mcpServer.ts:202` from `ctx.getUserDeniedBundleIds()`) — the per-user
    /// deny list from Settings → Computer Use → Denied apps. `handleToolCall`
    /// strips these from a stale grant on every call
    /// (`toolCalls.ts:3505-3516`). [`WrapperDispatcher::dispatch_overrides`]
    /// fills it from [`user_denied_bundle_ids`], read fresh per call; an empty
    /// list is legacy's `.some()` no-op (`toolCalls.ts:3503-3506`).
    pub user_denied_bundle_ids: Vec<String>,
}

impl Default for CuDispatchOverrides {
    /// A bare overrides value keeps every privacy guard ON
    /// (`ALL_SUB_GATES_ON`, `subGates.ts:3-10`) — the safe default when no
    /// binder supplied the gates.
    fn default() -> Self {
        Self {
            allowed_apps: Vec::new(),
            grant_flags: CuGrantFlags::DEFAULT,
            selected_display_id: None,
            last_screenshot: None,
            on_permission_request: None,
            sub_gates: CuSubGates::ALL_ON,
            get_clipboard_stash: None,
            on_clipboard_stash_changed: None,
            user_denied_bundle_ids: Vec::new(),
        }
    }
}

/// `handleToolCall`'s allowlist normalization (`toolCalls.ts:3505-3523`) applied
/// to one session's grants:
///
/// (a) strip user-denied — a grant persisted before the user added the app to
///     Settings → Denied apps must not survive;
/// (b) strip policy-denied — the same story for a blocklist addition;
/// (c) backfill the tier — a grant persisted before the tier field existed has
///     `tier: None`, which [`crate::computer_use::dispatch`] would otherwise have
///     to treat as `"full"` (wrong for a legacy Chrome grant). Assign the
///     hardcoded per-category tier.
///
/// Returns `None` when nothing needed changing — legacy's `.some()` guard
/// (`:3503-3506`) keeps the hot path zero-alloc.
pub fn normalize_grants(
    grants: &[GrantedApp],
    user_denied_bundle_ids: &[String],
) -> Option<Vec<GrantedApp>> {
    let needs_work = grants.iter().any(|grant| {
        grant.tier.is_none()
            || user_denied_bundle_ids.contains(&grant.bundle_id)
            || is_policy_denied(Some(&grant.bundle_id), &grant.display_name)
    });
    if !needs_work {
        return None;
    }
    Some(
        grants
            .iter()
            .filter(|grant| !user_denied_bundle_ids.contains(&grant.bundle_id))
            .filter(|grant| !is_policy_denied(Some(&grant.bundle_id), &grant.display_name))
            .map(|grant| match grant.tier {
                Some(_) => grant.clone(),
                None => GrantedApp {
                    tier: Some(get_default_tier_for_app(
                        Some(&grant.bundle_id),
                        &grant.display_name,
                    )),
                    ..grant.clone()
                },
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// The per-user deny list (Settings → Computer Use → Denied apps)
// ---------------------------------------------------------------------------

/// The settings key the per-user Computer Use deny list lives under.
///
/// Legacy keeps the list behind `ComputerUseSessionContext.getUserDeniedBundleIds`
/// (`packages/@ant/computer-use-mcp/src/types.ts:292`), which
/// `bindSessionContext` copies into the per-call overrides
/// (`mcpServer.ts:199-202`) and `handleToolCall` then subtracts from every
/// grant (`toolCalls.ts:3505-3523`). The only host in this tree that answers
/// that getter is `src/utils/computerUse/wrapper.tsx:62-65`, and it returns
/// `[]` — "cc-2 has no Settings page for user-denied apps yet" (`:64`). The
/// value the Rust host feeds therefore has to come from the settings chain,
/// under this key, rather than from a restored empty default.
pub const COMPUTER_USE_SETTINGS_KEY: &str = "computerUse";

/// The member of [`COMPUTER_USE_SETTINGS_KEY`] holding the denied bundle ids:
/// `{"computerUse": {"deniedApps": ["com.google.Chrome"]}}`.
pub const DENIED_APPS_SETTINGS_KEY: &str = "deniedApps";

/// `getUserDeniedBundleIds` (`src/utils/computerUse/wrapper.tsx:64-65`).
///
/// Reads the **user** settings chain only — `~/.codeness/settings.json`, then
/// `~/.codeness/config.json`, then `~/.codeness/settings.json`, later winning
/// ([`crate::config::SettingsPaths::read_user_setting`]) — deliberately not
/// the project / local / policy / `--settings` layers: this is the *user's*
/// deny list, and a repository must not be able to widen it by committing a
/// key. The read happens per call, like `getSubGates()`
/// (`toolCalls.ts:3611-3613`), so an edit made while the session runs lands on
/// the next tool call.
///
/// Every failure mode is legacy's no-op, never a panic: an unresolvable config
/// home, an absent key, a `computerUse` that is not an object, a `deniedApps`
/// that is not an array, and non-string or blank entries all contribute
/// nothing — which leaves [`normalize_grants`]'s `.some()` guard
/// (`toolCalls.ts:3503-3506`) returning `None`.
pub fn user_denied_bundle_ids() -> Vec<String> {
    let Some(computer_use) = crate::config::SettingsPaths::resolve()
        .ok()
        .and_then(|paths| paths.read_user_setting(COMPUTER_USE_SETTINGS_KEY))
    else {
        return Vec::new();
    };
    denied_bundle_ids_from_setting(&computer_use)
}

/// The shape half of [`user_denied_bundle_ids`], split out so the malformed
/// cases are pinnable without a filesystem.
///
/// The array is the only accepted carrier; each entry is trimmed and blank
/// entries are dropped, so a hand-edited `[" com.google.Chrome "]` still
/// denies Chrome while a stray `[""]` denies nothing (an empty bundle id
/// matching nothing is the desired outcome, not a default-deny).
pub fn denied_bundle_ids_from_setting(computer_use: &serde_json::Value) -> Vec<String> {
    let Some(items) = computer_use
        .get(DENIED_APPS_SETTINGS_KEY)
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|bundle_id| !bundle_id.is_empty())
        .map(str::to_owned)
        .collect()
}

impl std::fmt::Debug for CuDispatchOverrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CuDispatchOverrides")
            .field("allowed_apps", &self.allowed_apps)
            .field("grant_flags", &self.grant_flags)
            .field("selected_display_id", &self.selected_display_id)
            .field("last_screenshot", &self.last_screenshot)
            .field("user_denied_bundle_ids", &self.user_denied_bundle_ids)
            .field(
                "on_permission_request",
                &self.on_permission_request.as_ref().map(|_| "Some(handler)"),
            )
            .field("sub_gates", &self.sub_gates)
            .field(
                "get_clipboard_stash",
                &self.get_clipboard_stash.as_ref().map(|_| "Some(seam)"),
            )
            .field(
                "on_clipboard_stash_changed",
                &self
                    .on_clipboard_stash_changed
                    .as_ref()
                    .map(|_| "Some(seam)"),
            )
            .finish()
    }
}

impl CuDispatchOverrides {
    pub fn allowed_bundle_ids(&self) -> Vec<String> {
        self.allowed_apps
            .iter()
            .map(|app| app.bundle_id.clone())
            .collect()
    }

    pub fn is_allowed(&self, bundle_id: &str) -> bool {
        self.allowed_apps
            .iter()
            .any(|app| app.bundle_id == bundle_id)
    }
}

/// The result of a tool call as it crosses the wrapper. Legacy's
/// `CuCallToolResult` is an MCP `CallToolResult` + piggybacked `telemetry`; the
/// wrapper strips `telemetry` before returning and maps `content`
/// (`wrapper.tsx:257-281`). Modelled just enough for the gate's error results.
#[derive(Clone, Debug, PartialEq)]
pub struct CuCallResult {
    /// `isError` — the tool-error arm.
    pub is_error: bool,
    /// The content blocks (wrapper maps image/text; see
    /// [`map_to_api_blocks`]).
    pub content: Vec<CuContentBlock>,
    /// `telemetry.error_kind`, stripped on the way out but present for the
    /// gate's own debug line (`wrapper.tsx:258-260`).
    pub error_kind: Option<&'static str>,
    /// The `screenshot` piggyback (`toolCalls.ts:118-122`). The binder stashes
    /// it after a `screenshot` call; the MCP layer never sees it.
    pub screenshot: Option<ScreenshotResult>,
}

impl CuCallResult {
    /// `errorResult(text, errorKind)` (`toolCalls.ts:128-134`).
    pub fn error(text: impl Into<String>, error_kind: &'static str) -> Self {
        Self {
            is_error: true,
            content: vec![CuContentBlock::Text { text: text.into() }],
            error_kind: Some(error_kind),
            screenshot: None,
        }
    }

    /// `okText(text)` (`toolCalls.ts:136-138`).
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            is_error: false,
            content: vec![CuContentBlock::Text { text: text.into() }],
            error_kind: None,
            screenshot: None,
        }
    }
}

/// The subset of package content blocks the wrapper touches
/// (`wrapper.tsx:268-278`): CU emits only `text` and pre-sized `image`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CuContentBlock {
    Text { text: String },
    Image { mime_type: String, data: String },
}

/// The dispatch the gate hands off to *after* it clears the lock. Legacy's is
/// `handleToolCall` (`toolCalls.ts`); production supplies
/// [`crate::computer_use::dispatch::dispatch_tool_call`], tests a recorder.
/// The overrides are built by [`WrapperDispatcher::call_tool`], exactly where
/// `bindSessionContext` builds them (`mcpServer.ts:186-231`).
pub type DispatchFn<'a> =
    dyn Fn(&str, &serde_json::Value, &CuDispatchOverrides) -> CuCallResult + 'a;

/// The gate status returned before dispatch — mirrors
/// `bindSessionContext`'s early-return arms (`mcpServer.ts:142-184`).
#[derive(Clone, Debug, PartialEq)]
pub enum GateOutcome {
    /// Gate passed; the caller proceeds to dispatch.
    Proceed,
    /// The gate short-circuited with an error result (lock held / lost race).
    ShortCircuit(CuCallResult),
}

/// `defersLockAcquire` (`toolCalls.ts:772-777`) — `request_access` and
/// `list_granted_applications` check the lock but do not acquire it, so the
/// enter notification / overlay only fires on the first action tool.
pub fn defers_lock_acquire(tool_name: &str) -> bool {
    tool_name == "request_access" || tool_name == "list_granted_applications"
}

/// The dispatcher wrapped by [`bind_session_context`]. Holds the ctx and the
/// cached binding (mirrors `wrapper.tsx:49-55` `binding` / `getOrBind`).
pub struct WrapperDispatcher {
    ctx: Arc<SessionContext>,
    /// `bindSessionContext`'s `lastScreenshot` cell (`mcpServer.ts:98`). Lives
    /// on the dispatcher, not on `ctx`, so hosts need only hold the returned
    /// dispatcher — legacy says so explicitly at `:85-88`.
    last_screenshot: Mutex<Option<Arc<ScreenshotResult>>>,
}

impl WrapperDispatcher {
    /// `getOrBind` (`wrapper.tsx:230-238`) — bind once per process. The Rust port
    /// binds once by construction; a caller that wants per-process caching holds
    /// one `WrapperDispatcher` in an `OnceLock`.
    pub fn bind(ctx: Arc<SessionContext>) -> Self {
        Self {
            ctx,
            last_screenshot: Mutex::new(None),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn ctx(&self) -> &Arc<SessionContext> {
        &self.ctx
    }

    /// The stashed blob, cloned for callers that need to assert the binder kept
    /// it (`mcpServer.ts:241-246`).
    pub fn last_screenshot(&self) -> Option<Arc<ScreenshotResult>> {
        self.last_screenshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `mcpServer.ts:186-231` — build the overrides fresh for one call.
    pub fn dispatch_overrides(&self) -> CuDispatchOverrides {
        let state = self
            .ctx
            .app_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // `wrapPermission` (`mcpServer.ts:100-117`): call the host handler, merge
        // the response into the *current* session state, persist via
        // `onAllowedAppsChanged`, return the response. Built fresh per call so the
        // merge reads the live allowlist, not the pre-call snapshot.
        let on_permission_request = self.ctx.on_permission_request.as_ref().map(|inner| {
            let inner = Arc::clone(inner);
            let ctx = Arc::clone(&self.ctx);
            Arc::new(move |req: &CuPermissionRequest| {
                let response = inner(req);
                let (apps, flags) = {
                    let st = ctx.app_state.lock().unwrap_or_else(|p| p.into_inner());
                    merge_permission_response(&st.allowed_apps, st.grant_flags, &response, req)
                };
                (ctx.hooks.log_debug)(&format!(
                    "[Computer Use MCP] permission result: granted={} denied={}",
                    response.granted.len(),
                    response.denied.len()
                ));
                ctx.on_allowed_apps_changed(apps, flags);
                response
            }) as CuPermissionHandler
        });
        let stash_get_ctx = Arc::clone(&self.ctx);
        let stash_set_ctx = Arc::clone(&self.ctx);
        CuDispatchOverrides {
            allowed_apps: state.allowed_apps.clone(),
            grant_flags: state.grant_flags,
            selected_display_id: state.selected_display_id,
            last_screenshot: self.last_screenshot(),
            on_permission_request,
            // `adapter.getSubGates()` (`toolCalls.ts:3611-3613`) — read FRESH
            // every call so a GrowthBook flip takes effect mid-session.
            sub_gates: get_chicago_sub_gates(),
            get_clipboard_stash: Some(Arc::new(move || stash_get_ctx.get_clipboard_stash())),
            on_clipboard_stash_changed: Some(Arc::new(move |stash| {
                stash_set_ctx.on_clipboard_stash_changed(stash);
            })),
            // `overrides.userDeniedBundleIds` (`types.ts:362-482`,
            // `mcpServer.ts:202`) — the Settings-driven deny list, read fresh
            // per call from the user settings chain ([`user_denied_bundle_ids`])
            // so an edit to Settings → Computer Use → Denied apps lands on the
            // next tool call. Empty when the key is absent: legacy's `.some()`
            // guard then treats it as a no-op (`toolCalls.ts:3503-3506`).
            user_denied_bundle_ids: user_denied_bundle_ids(),
        }
    }

    /// The ported **async lock gate** (`mcpServer.ts:142-184`) followed by the
    /// dispatch, which is where `wrapper.tsx`'s `.call()` reaches the binder.
    ///
    /// Order, exactly legacy's:
    /// 1. `check_cu_lock`; `holder != None && !is_self` → `cu_lock_held` error
    ///    (`mcpServer.ts:148-158`).
    /// 2. `holder == None && !defers` → `acquire_cu_lock` (`:159-160`); a throw
    ///    becomes the `cu_lock_held` error (the O_EXCL acquire throws when it
    ///    loses a race, `wrapper.tsx:209-211`).
    /// 3. Re-check (`:168-178`); still not the holder → `cu_lock_held` error.
    ///    Legacy also calls `resetMouseButtonHeld()` here; that held-state flag
    ///    now lives in [`crate::computer_use::dispatch`].
    /// 4. Dispatch, and surface `telemetry.error_kind` to the debug log
    ///    (`wrapper.tsx:257-260`).
    pub fn call_tool(
        &self,
        name: &str,
        args: &serde_json::Value,
        dispatch: &DispatchFn,
    ) -> CuCallResult {
        let gate = self.run_gate(name);
        match gate {
            GateOutcome::ShortCircuit(result) => result,
            GateOutcome::Proceed => {
                let overrides = self.dispatch_overrides();
                let mut result = dispatch(name, args, &overrides);
                // `mcpServer.ts:241-246` — a screenshot result is stashed for
                // the next coordinate transform, never forwarded to the SDK.
                if let Some(shot) = result.screenshot.clone() {
                    *self
                        .last_screenshot
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(shot));
                }
                if let Some(kind) = result.error_kind {
                    (self.ctx.hooks.log_debug)(&format!(
                        "[Computer Use MCP] {name} error_kind={kind}"
                    ));
                    // `wrapper.tsx:257` — telemetry is stripped on the way out.
                    result.error_kind = None;
                }
                result
            }
        }
    }

    /// The gate alone (`mcpServer.ts:142-184`), so a caller/test can assert the
    /// acquire happened without a dispatch.
    pub fn run_gate(&self, name: &str) -> GateOutcome {
        // 1. check.
        let lock = self.ctx.check_cu_lock();
        if let Some(holder) = &lock.holder {
            if !lock.is_self {
                let msg = format_lock_held(holder);
                return GateOutcome::ShortCircuit(CuCallResult::error(msg, "cu_lock_held"));
            }
        }
        // 2. acquire when free + non-deferring.
        if lock.holder.is_none() && !defers_lock_acquire(name) {
            if let Err(err) = self.ctx.acquire_cu_lock() {
                // `wrapper.tsx:209-211` — acquire throws when blocked.
                return GateOutcome::ShortCircuit(CuCallResult::error(err, "cu_lock_held"));
            }
            // `toolCalls.ts:2505-2509` — a fresh holder must not inherit a
            // prior session's mid-drag state.
            crate::computer_use::dispatch::reset_mouse_button_held();
            // 3. re-check — the await yielded, another session may have won.
            let recheck = self.ctx.check_cu_lock();
            if let Some(holder) = &recheck.holder {
                if !recheck.is_self {
                    let msg = format_lock_held(holder);
                    return GateOutcome::ShortCircuit(CuCallResult::error(msg, "cu_lock_held"));
                }
            }
        }
        GateOutcome::Proceed
    }
}

/// `getComputerUseMCPToolOverrides` (`wrapper.tsx:248-287`) — the `.call()`
/// override. Production binds one dispatcher per process; this is the
/// entry the (unported) tool surface calls.
pub fn bind_session_context(ctx: Arc<SessionContext>) -> WrapperDispatcher {
    WrapperDispatcher::bind(ctx)
}

/// `runPermissionDialog`'s fail-safe return (`wrapper.tsx:296-306`): when there
/// is no `setToolJSX` (non-interactive session) the dialog resolves denied with
/// default flags rather than hanging. The React dialog is not ported.
pub fn permission_fallback() -> PermissionResponse {
    PermissionResponse {
        granted: Vec::new(),
        denied: Vec::new(),
        flags: CuGrantFlags::DEFAULT,
        user_consented: None,
    }
}

/// `ResolvedAppRequest` (`types.ts:126-139`), narrowed to the fields this port's
/// resolution + grant merge consume. `isSentinel` / `proposedTier` belong to the
/// unported tier/sentinel surface (residual); a grant here carries `tier: None`
/// (legacy back-compat `"full"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CuRequestedApp {
    pub requested_name: String,
    pub bundle_id: Option<String>,
    pub display_name: String,
    pub already_granted: bool,
}

/// `CuPermissionRequest` (`types.ts:147-186`), narrowed: the TCC panel
/// (`tccState`, darwin-only) and `autoUnhideEnabled` are unported edges.
/// `requested_flags` models `Partial<CuGrantFlags>` as all-bool — `false`
/// means "not requested", and the truthy-only merge ([`merge_permission_response`])
/// can never revoke through a `false`, so the observable behaviour matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CuPermissionRequest {
    pub request_id: String,
    pub reason: String,
    pub apps: Vec<CuRequestedApp>,
    pub requested_flags: CuGrantFlags,
    pub screenshot_filtering: &'static str,
    /// `willHide` (`types.ts:147-186`, filled at `toolCalls.ts:1225-1228`) —
    /// the apps `prepareForAction` will hide if the user approves. Empty when
    /// nothing would be hidden, which is legacy's "field omitted" case
    /// (`:966-970`).
    pub will_hide: Vec<crate::computer_use::seams::AppIdentity>,
}

/// `onPermissionRequest` (`types.ts:398`) — the approval handler seam. Synchronous
/// here (the ratatui prompt blocks in place); legacy's `AbortSignal` dismissal is
/// the dialog's own concern and is not threaded through this port.
pub type CuPermissionHandler =
    Arc<dyn Fn(&CuPermissionRequest) -> PermissionResponse + Send + Sync>;

/// `mergePermissionResponse` (`mcpServer.ts:58-77`): dedupe `granted` into
/// `existing` on bundleId, spread truthy-only flags over defaults+existing. A
/// later `request_access` that does not request clipboard cannot revoke an
/// earlier clipboard grant — revocation lives in a Settings page, not here.
///
/// `request` supplies the display name for each newly granted bundle id (legacy's
/// `AppGrant` carries it from the dialog; this port's [`PermissionResponse`]
/// carries bundle ids, so the name is resolved from the request, falling back to
/// the bundle id). `grantedAt` is stamped at merge time (`Date.now()`).
///
/// The tier is [`get_default_tier_for_app`] — legacy's `AppGrant.tier` is
/// `ResolvedAppRequest.proposedTier` (`toolCalls.ts:1213`), which
/// `buildAccessRequest` fills with `getDefaultTierForApp` (`:837`).
pub fn merge_permission_response(
    existing: &[GrantedApp],
    existing_flags: CuGrantFlags,
    response: &PermissionResponse,
    request: &CuPermissionRequest,
) -> (Vec<GrantedApp>, CuGrantFlags) {
    let mut apps = existing.to_vec();
    for bundle_id in &response.granted {
        if apps.iter().any(|app| &app.bundle_id == bundle_id) {
            continue;
        }
        let display_name = request
            .apps
            .iter()
            .find(|app| app.bundle_id.as_deref() == Some(bundle_id.as_str()))
            .map(|app| app.display_name.clone())
            .unwrap_or_else(|| bundle_id.clone());
        // `toolCalls.ts:1213` — the tier is `proposedTier` (`getDefaultTierForApp`,
        // `:837`), computed before the name moves into the grant.
        let tier = get_default_tier_for_app(Some(bundle_id.as_str()), &display_name);
        apps.push(GrantedApp {
            bundle_id: bundle_id.clone(),
            display_name,
            granted_at: crate::computer_use::now_ms(),
            tier: Some(tier),
        });
    }
    let flags = CuGrantFlags {
        clipboard_read: existing_flags.clipboard_read || response.flags.clipboard_read,
        clipboard_write: existing_flags.clipboard_write || response.flags.clipboard_write,
        system_key_combos: existing_flags.system_key_combos || response.flags.system_key_combos,
    };
    (apps, flags)
}

/// The production `onPermissionRequest` (`wrapper.tsx:84` → `runPermissionDialog`).
/// Asks the human through the existing ratatui approval seam
/// ([`crate::tty::request_approval`]) and maps the answer with
/// [`tty_permission_response`]. Headless / dismissed / rejected → fail-safe deny.
pub fn tty_permission_handler() -> CuPermissionHandler {
    Arc::new(|req: &CuPermissionRequest| {
        let answer = crate::tty::request_approval(&cu_approval_request(req));
        tty_permission_response(req, answer)
    })
}

/// The ratatui [`crate::tty::ApprovalRequest`] for a CU access request. The React
/// `ComputerUseApproval` tree is not ported (SCOPE_FROZEN §8); this is the generic
/// yes/no approval carrying the model's reason and the resolved app names.
pub fn cu_approval_request(req: &CuPermissionRequest) -> crate::tty::ApprovalRequest {
    let names: Vec<&str> = req
        .apps
        .iter()
        .map(|app| app.display_name.as_str())
        .collect();
    let question = if names.is_empty() {
        "Allow Claude to use the computer for this session?".to_owned()
    } else {
        format!("Allow Claude to control {}?", names.join(", "))
    };
    crate::tty::ApprovalRequest {
        tool_name: "mcp__computer-use__request_access".to_owned(),
        tool_input: serde_json::json!({
            "reason": req.reason,
            "apps": req.apps.iter().map(|app| app.requested_name.clone()).collect::<Vec<_>>(),
        }),
        title: "Computer use".to_owned(),
        subtitle: String::new(),
        question,
        message: Some(req.reason.clone()),
        summary: format!("request_access({})", names.join(", ")),
        options: vec![
            crate::tty::ApprovalOption {
                kind: crate::tty::ApprovalOptionKind::AcceptOnce,
                label: "Yes".to_owned(),
            },
            crate::tty::ApprovalOption {
                kind: crate::tty::ApprovalOptionKind::Reject,
                label: "No".to_owned(),
            },
        ],
    }
}

/// Map a ratatui approval answer to a [`PermissionResponse`]. A yes grants every
/// *resolved* app and denies the unresolved ones `not_installed` (the legacy
/// dialog greys those out); the requested flags ride through. Anything else —
/// `Rejected`, a dismissal, the headless `Ok(None)`, or a dialog error — is the
/// fail-safe deny ([`permission_fallback`], `wrapper.tsx:296-306`).
pub fn tty_permission_response(
    req: &CuPermissionRequest,
    answer: anyhow::Result<Option<crate::tty::ApprovalAnswer>>,
) -> PermissionResponse {
    match answer {
        Ok(Some(crate::tty::ApprovalAnswer::Accepted { .. })) => {
            let mut granted = Vec::new();
            let mut denied = Vec::new();
            for app in &req.apps {
                match &app.bundle_id {
                    Some(id) => granted.push(id.clone()),
                    None => denied.push(CuDeniedApp {
                        bundle_id: app.requested_name.clone(),
                        reason: "not_installed",
                    }),
                }
            }
            PermissionResponse {
                granted,
                denied,
                flags: req.requested_flags,
                user_consented: Some(true),
            }
        }
        _ => permission_fallback(),
    }
}

/// `CuPermissionResponse` (`types.ts:193-209`). `granted` carries bundle ids
/// (the display name is resolved at merge time from the request); `denied`
/// carries the legacy `{bundleId, reason}` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionResponse {
    pub granted: Vec<String>,
    pub denied: Vec<CuDeniedApp>,
    pub flags: CuGrantFlags,
    pub user_consented: Option<bool>,
}

/// One `denied` entry (`types.ts:196`): `reason` is `"user_denied"` or
/// `"not_installed"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CuDeniedApp {
    pub bundle_id: String,
    pub reason: &'static str,
}

/// `wrapper.tsx:268-278` — MCP content blocks → Anthropic API blocks. CU emits
/// only text and pre-sized JPEG, so the image arm is a direct base64 map (no
/// resize); anything else coerces to empty text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn map_to_api_blocks(content: &[CuContentBlock]) -> Vec<CuContentBlock> {
    content
        .iter()
        .map(|item| match item {
            CuContentBlock::Image { mime_type, data } => CuContentBlock::Image {
                mime_type: if mime_type.is_empty() {
                    "image/jpeg".to_owned()
                } else {
                    mime_type.clone()
                },
                data: data.clone(),
            },
            CuContentBlock::Text { text } => CuContentBlock::Text { text: text.clone() },
        })
        .collect()
}

/// A convenience constructor for the coordinate mode a session dispatches with
/// (`wrapper.tsx:235`, `getChicagoCoordinateMode`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dispatch_coordinate_mode() -> CoordinateMode {
    crate::computer_use::gates::get_chicago_coordinate_mode()
}




























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
