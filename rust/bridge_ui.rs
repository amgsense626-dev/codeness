//! Remote Control status/UI surface.
//!
//! Port of `src/bridge/bridgeUI.ts` (530 lines) — `createBridgeLogger`, the
//! terminal-facing logger used by `claude remote-control`. Everything it
//! touches is re-implemented here rather than imported, because the sibling TS
//! files it reads from are not part of this module:
//!
//! * `src/bridge/bridgeStatusUtil.ts` — state type, activity expiry, timestamp,
//!   URL builders, footer strings, OSC 8 hyperlink wrapping, the
//!   `truncatePrompt` / `formatDuration` delegates. Ported below
//!   (`build_bridge_connect_url`, `build_bridge_session_url`,
//!   `build_idle_footer_text`, `truncate_prompt`, `format_duration`, …).
//! * `src/bridge/sessionIdCompat.ts` — `toCompatSessionId`, the `cse_` →
//!   `session_` retag. Ported as [`to_compat_session_id`].
//! * `src/constants/product.ts` — `getClaudeAiBaseUrl` / `getRemoteSessionUrl`.
//!   Ported as [`get_claude_ai_base_url`] / [`get_remote_session_url`].
//! * `src/constants/figures.ts` — the three bridge indicator constants.
//! * `src/utils/format.ts` — `formatDuration`, `truncateToWidth`.
//! * `src/ink/stringWidth.ts` — display width, approximated (see
//!   [`string_width`]).
//! * `chalk` — a minimal faithful subset: the exact escape sequences for the
//!   styles bridgeUI uses (`dim`, `italic`, `green`, `cyan`, `yellow`, `red`,
//!   `white`), including chalk's multi-line re-wrap and inner-close
//!   replacement. Color is disabled when chalk would disable it (`FORCE_COLOR`
//!   / `NO_COLOR` / `TERM=dumb` / non-TTY); callers may force either mode.
//!
//! # Not ported (deliberate, documented)
//!
//! * **QR generation.** Legacy calls the npm `qrcode` package's `toString`.
//!   Encoding QR symbols is a large independent port, so [`QrGenerator`] is a
//!   seam: the default generator produces no lines (the same visible state as a
//!   hidden QR) and a real encoder can be plugged in later.
//! * **Timers.** The 150 ms `setInterval` connecting spinner is a caller-driven
//!   [`BridgeUiLogger::tick_connecting`]; the host bridge owns the timer.
//! * **Async QR render.** Legacy's `regenerateQr().then(renderStatusLine)` is
//!   folded into the explicit render that `updateIdleStatus` / `setAttached`
//!   already perform. `printBanner` only populates the QR lines; it never
//!   renders an idle frame ahead of its banner (legacy's async completion
//!   produced a timing-dependent frame that the connecting spinner immediately
//!   overwrote).
//! * **`logForDebugging`.** Routed to the `debug` callback with the same
//!   message text (`[bridge:ui] clearStatusLines count=N`,
//!   `QR code generation failed: …`).
//!
//! `src/bridge/bridgePermissionCallbacks.ts` is *not* used by bridgeUI.ts — the
//! permission request/response plumbing lives in `bridgeMain.ts` — so nothing
//! from it is duplicated here.
//!
//! # Not wired
//!
//! Nothing declares *a caller* of this module yet. `mod bridge_ui;` is at
//! `rust/main.rs`, next to the other bridge modules, but the whole bridge entry
//! point it serves is gated off in a build from this tree:
//! `src/entrypoints/cli.tsx:112` guards `remote-control|rc|remote|sync|bridge`
//! on `feature('BRIDGE_MODE')`, and a bun run of
//! `.tmp-vim-probe/feature-all-gates-probe.ts` measures all 87 feature literals
//! FALSE (`BRIDGE_MODE = 'FALSE'`). Legacy's only consumer is the bridge host
//! `src/bridge/bridgeMain.ts:31` (`import { createBridgeLogger } from './bridgeUI.js'`),
//! which itself is only reachable through that gate. Wiring [`BridgeUiLogger`]
//! as the host logger (`crate::bridge_main::BridgeLogger`, replacing
//! `StderrBridgeLogger`) would make this CLI chattier than the spec it ports —
//! the §7 dead-code failure mode `docs/rust-rewrite/FEATURE_INVENTORY.md`
//! forbids. What would make this live: `BRIDGE_MODE` true, i.e. the
//! remote-control fast path dispatching to the host again. The module doc's
//! "Not wired" note is pinned against `src/` by
//! `tests::legacy_bridge_ui_consumer_is_gated`; restoring the gate reddens it
//! instead of quietly making this reachable.

use std::io::IsTerminal;
use std::sync::{Arc, Mutex, MutexGuard};

use time::OffsetDateTime;

// ---------------------------------------------------------------------------
// Constants (`src/constants/figures.ts:38-45`, `bridgeStatusUtil.ts:18`)
// ---------------------------------------------------------------------------

/// `BRIDGE_SPINNER_FRAMES` (`figures.ts:38-43`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_SPINNER_FRAMES: [&str; 4] = [
    "\u{00b7}|\u{00b7}",
    "\u{00b7}/\u{00b7}",
    "\u{00b7}\u{2014}\u{00b7}",
    "\u{00b7}\\\u{00b7}",
];

/// `BRIDGE_READY_INDICATOR` (`figures.ts:44`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_READY_INDICATOR: &str = "\u{00b7}\u{2714}\u{fe0e}\u{00b7}";

/// `BRIDGE_FAILED_INDICATOR` (`figures.ts:45`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BRIDGE_FAILED_INDICATOR: &str = "\u{00d7}";

/// `TOOL_DISPLAY_EXPIRY_MS` (`bridgeStatusUtil.ts:18`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TOOL_DISPLAY_EXPIRY_MS: i64 = 30_000;

/// `SHIMMER_INTERVAL_MS` (`bridgeStatusUtil.ts:21`) — also the connecting
/// spinner interval (`bridgeUI.ts:176`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SHIMMER_INTERVAL_MS: u64 = 150;

/// The `chalk.dim(' · ')` separator used between status fragments.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DOT_SEP: &str = " \u{00b7} ";

/// `claude.ai` bases (`src/constants/product.ts:4-6`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_BASE_URL: &str = "https://claude.ai";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_STAGING_BASE_URL: &str = "https://claude-ai.staging.ant.dev";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDE_AI_LOCAL_BASE_URL: &str = "http://localhost:4000";

/// `FAILED_FOOTER_TEXT` (`bridgeStatusUtil.ts:154`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FAILED_FOOTER_TEXT: &str = "Something went wrong, please try again";

// ---------------------------------------------------------------------------
// Types (local copies; see the module docs for the wiring plan)
// ---------------------------------------------------------------------------

/// `StatusState` (`bridgeStatusUtil.ts:10-15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum StatusState {
    Idle,
    Attached,
    Titled,
    Reconnecting,
    Failed,
}

/// `SpawnMode` (`types.ts`). Wire/CLI spellings are the TS string values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SpawnMode {
    SingleSession,
    Worktree,
    SameDir,
}

impl SpawnMode {
    /// The exact string legacy interpolates (`${config.spawnMode}`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SpawnMode::SingleSession => "single-session",
            SpawnMode::Worktree => "worktree",
            SpawnMode::SameDir => "same-dir",
        }
    }
}

impl std::fmt::Display for SpawnMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `SessionActivityType` (`types.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SessionActivityType {
    ToolStart,
    Text,
    Result,
    Error,
}

/// `SessionActivity` (`types.ts:SessionActivity`). Field names mirror the Rust
/// `bridge_main` copy (`kind`, `summary`, `timestamp`) so wiring stays a field
/// copy.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionActivity {
    pub kind: SessionActivityType,
    /// e.g. `"Editing src/foo.ts"`, `"Reading package.json"`.
    pub summary: String,
    pub timestamp: i64,
}

/// The fields of `BridgeConfig` (`types.ts`) that `printBanner` reads
/// (`bridgeUI.ts:295-320`). Deliberately minimal: other modules own the rest.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeConfig {
    pub session_ingress_url: String,
    pub spawn_mode: SpawnMode,
    pub max_sessions: f64,
    pub sandbox: bool,
}

/// Per-session display info (`bridgeUI.ts:81-84`).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionDisplayInfo {
    pub title: Option<String>,
    pub url: String,
    pub activity: Option<SessionActivity>,
}

// ---------------------------------------------------------------------------
// URL builders (`bridgeStatusUtil.ts:39-58`, `product.ts:39-76`,
// `sessionIdCompat.ts:toCompatSessionId`)
// ---------------------------------------------------------------------------

/// `isRemoteSessionLocal` (`product.ts:27-32`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_remote_session_local(session_id: Option<&str>, ingress_url: Option<&str>) -> bool {
    session_id.map(|s| s.contains("_local_")).unwrap_or(false)
        || ingress_url
            .map(|s| s.contains("localhost"))
            .unwrap_or(false)
}

/// `isRemoteSessionStaging` (`product.ts:17-22`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_remote_session_staging(session_id: Option<&str>, ingress_url: Option<&str>) -> bool {
    session_id.map(|s| s.contains("_staging_")).unwrap_or(false)
        || ingress_url.map(|s| s.contains("staging")).unwrap_or(false)
}

/// `getClaudeAiBaseUrl` (`product.ts:39-50`). Order matters: local wins over
/// staging.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_claude_ai_base_url(session_id: Option<&str>, ingress_url: Option<&str>) -> String {
    if is_remote_session_local(session_id, ingress_url) {
        return CLAUDE_AI_LOCAL_BASE_URL.to_string();
    }
    if is_remote_session_staging(session_id, ingress_url) {
        return CLAUDE_AI_STAGING_BASE_URL.to_string();
    }
    CLAUDE_AI_BASE_URL.to_string()
}

/// `toCompatSessionId` (`sessionIdCompat.ts:31-35`). The GrowthBook shim
/// gate (`tengu_bridge_repl_v2_cse_shim_enabled`) defaults to *active*, and
/// when the gate is unregistered it stays active too; no Rust caller can
/// observe the gate going off in this build, so the shim always retags.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compat_session_id(id: &str) -> String {
    if !id.starts_with("cse_") {
        return id.to_string();
    }
    format!("session_{}", &id["cse_".len()..])
}

/// `getRemoteSessionUrl` (`product.ts:65-76`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_remote_session_url(session_id: &str, ingress_url: Option<&str>) -> String {
    let compat_id = to_compat_session_id(session_id);
    let base = get_claude_ai_base_url(Some(&compat_id), ingress_url);
    format!("{base}/code/{compat_id}")
}

/// `buildBridgeConnectUrl` (`bridgeStatusUtil.ts:39-45`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_bridge_connect_url(environment_id: &str, ingress_url: Option<&str>) -> String {
    let base = get_claude_ai_base_url(None, ingress_url);
    format!("{base}/code?bridge={environment_id}")
}

/// `buildBridgeSessionUrl` (`bridgeStatusUtil.ts:52-58`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_bridge_session_url(
    session_id: &str,
    environment_id: &str,
    ingress_url: Option<&str>,
) -> String {
    format!(
        "{}?bridge={environment_id}",
        get_remote_session_url(session_id, ingress_url)
    )
}

/// `wrapWithOsc8Link` (`bridgeStatusUtil.ts:161-163`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn wrap_with_osc8_link(text: &str, url: &str) -> String {
    format!("\x1b]8;;{url}\x07{text}\x1b]8;;\x07")
}

/// `buildIdleFooterText` (`bridgeStatusUtil.ts:144-146`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_idle_footer_text(url: &str) -> String {
    format!("Code everywhere with the Claude app or {url}")
}

/// `buildActiveFooterText` (`bridgeStatusUtil.ts:149-151`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_active_footer_text(url: &str) -> String {
    format!("Continue coding in the Claude app or {url}")
}

// ---------------------------------------------------------------------------
// JavaScript number / duration / width helpers
// ---------------------------------------------------------------------------

/// `Number.prototype.toString` shape for the values legacy interpolates
/// (`js_number` in `rust/bridge_main.rs:673`, same contract).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `formatDuration` (`src/utils/format.ts:34-105`) with legacy's default
/// options (`hideTrailingZeros` / `mostSignificantOnly` unset).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_duration(ms: f64) -> String {
    if ms < 60_000.0 {
        if ms == 0.0 {
            return "0s".to_string();
        }
        if ms < 1.0 {
            // `(ms / 1000).toFixed(1)`
            return format!("{:.1}s", ms / 1000.0);
        }
        return format!("{}s", (ms / 1000.0).floor() as i64);
    }

    let mut days = (ms / 86_400_000.0).floor() as i64;
    let mut hours = ((ms % 86_400_000.0) / 3_600_000.0).floor() as i64;
    let mut minutes = ((ms % 3_600_000.0) / 60_000.0).floor() as i64;
    let mut seconds = ((ms % 60_000.0) / 1000.0).round() as i64;

    // Rounding carry-over (`format.ts:57-69`).
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }

    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// Remove ANSI CSI and OSC sequences, mirroring `strip-ansi` for the shapes
/// this module produces (SGR colors and OSC 8 hyperlinks). Used by
/// [`string_width`] / [`count_visual_lines`] (`bridgeUI.ts:96-113`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI: consume through the first final byte 0x40..=0x7E.
                while let Some(n) = chars.next() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: consume through BEL or ST (`ESC \`).
                while let Some(n) = chars.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Zero-width codepoints: controls, combining marks, variation selectors,
/// joiners, BOM. Matches the families `stringWidth.ts:isZeroWidth` handles.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_zero_width(cp: u32) -> bool {
    if cp <= 0x1f || (0x7f..=0x9f).contains(&cp) {
        return true;
    }
    matches!(cp,
        0x00ad
        | 0x200b..=0x200d
        | 0x2060..=0x2064
        | 0xfeff
        | 0xfe00..=0xfe0f
        | 0xe0100..=0xe01ef
        | 0x0300..=0x036f
        | 0x1ab0..=0x1aff
        | 0x1dc0..=0x1dff
        | 0x20d0..=0x20ff
        | 0xfe20..=0xfe2f
        | 0x0900..=0x0d4f
        | 0x0e31
        | 0x0e34..=0x0e3a
        | 0x0e47..=0x0e4e
        | 0x0eb1
        | 0x0eb4..=0x0ebc
        | 0x0ec8..=0x0ecd
        | 0x0600..=0x0605
        | 0x06dd
        | 0x070f
        | 0x08e2
        | 0xd800..=0xdfff
        | 0xe0000..=0xe007f
    )
}

/// East Asian Wide / Fullwidth ranges (the subset that appears in titles and
/// paths). `eastAsianWidth(..., { ambiguousAsWide: false })` treats ambiguous
/// characters as narrow, so `·`, `×`, `—`, `…` are *not* in this table.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_wide(cp: u32) -> bool {
    matches!(cp,
        0x1100..=0x115f
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xa960..=0xa97f
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe4f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1faff
        | 0x20000..=0x3fffd
    )
}

/// Emoji-presentation bases that `stringWidth.ts` measures as two columns
/// (`getEmojiWidth`). `U+2714` (`✔`, used in the ready indicator) lives in the
/// 0x2600 block and is matched by `emoji-regex`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_emoji(cp: u32) -> bool {
    matches!(cp, 0x2600..=0x27bf | 0x1f1e6..=0x1f1ff)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn char_width(c: char) -> usize {
    let cp = c as u32;
    if is_zero_width(cp) {
        0
    } else if is_wide(cp) || is_emoji(cp) {
        2
    } else {
        1
    }
}

/// Terminal display width, ported from `src/ink/stringWidth.ts`.
///
/// The pure-ASCII fast path is exact (`code > 0x1f` counts one column, ESC is
/// excluded). For non-ASCII input ANSI is stripped and codepoints are summed
/// with [`char_width`]. This is a per-codepoint approximation of the grapheme
/// walk legacy performs through `Bun.stringWidth`: single emoji and CJK match,
/// while ZWJ sequences (e.g. 👩‍💻) may over-count. The only strings this module
/// measures are status text, titles, and tool summaries.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn string_width(input: &str) -> usize {
    if input.is_empty() {
        return 0;
    }
    let pure_ascii = input.chars().all(|c| (c as u32) < 127 && c != '\x1b');
    if pure_ascii {
        return input.chars().filter(|c| (*c as u32) > 0x1f).count();
    }

    let stripped = strip_ansi(input);
    if stripped.is_empty() {
        return 0;
    }
    stripped.chars().map(char_width).sum()
}

/// Split into grapheme-ish clusters: a base character plus any following
/// zero-width / extending codepoints. Enough for width-accurate truncation of
/// paths, titles, and CJK text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn grapheme_slices(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        let cp = ch as u32;
        let extends = is_zero_width(cp)
            || (0x1f3fb..=0x1f3ff).contains(&cp) // emoji skin-tone modifiers
            || cp == 0x200d;
        match start {
            None => start = Some(idx),
            Some(_) if extends => {}
            Some(_) => {
                out.push(&text[start.unwrap()..idx]);
                start = Some(idx);
            }
        }
    }
    if let Some(start) = start {
        out.push(&text[start..]);
    }
    out
}

/// `truncateToWidth` (`src/utils/truncate.ts:70-83`) / `truncatePrompt`
/// (`bridgeStatusUtil.ts:31`). Appends `…` when the text is cut.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_to_width(text: &str, max_width: usize) -> String {
    if string_width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 1 {
        return "\u{2026}".to_string();
    }

    // Fix: 只在真正截断时添加省略号，避免不必要的截断
    let ellipsis_width = 1;
    let available = max_width.saturating_sub(ellipsis_width);

    let mut width = 0;
    let mut result = String::new();
    let mut was_truncated = false;

    for segment in grapheme_slices(text) {
        let seg_width = string_width(segment);
        if width + seg_width > available {
            was_truncated = true;
            break;
        }
        result.push_str(segment);
        width += seg_width;
    }

    // 仅在实际发生截断时添加省略号
    if was_truncated {
        result.push('\u{2026}');
    }

    result
}

/// `truncatePrompt` alias (`bridgeStatusUtil.ts:31`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_prompt(text: &str, max_width: usize) -> String {
    truncate_to_width(text, max_width)
}

/// `countVisualLines` (`bridgeUI.ts:95-115`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn count_visual_lines(text: &str, columns: usize) -> i64 {
    let cols = if columns == 0 { 80 } else { columns };
    let mut count: i64 = 0;
    for logical in text.split('\n') {
        if logical.is_empty() {
            // Empty segment between consecutive \n — counts as 1 row.
            count += 1;
            continue;
        }
        let width = string_width(logical);
        count += std::cmp::max(1, (width as f64 / cols as f64).ceil() as i64);
    }
    if text.ends_with('\n') {
        count -= 1;
    }
    count
}

/// `timestamp()` (`bridgeStatusUtil.ts:23-29`), local time `HH:MM:SS`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(&time::macros::format_description!(
            "[hour]:[minute]:[second]"
        ))
        .unwrap()
}

// ---------------------------------------------------------------------------
// chalk subset
// ---------------------------------------------------------------------------

/// Whether SGR escapes are emitted. `Plain` matches chalk's level 0 (the state
/// in a non-TTY or under `NO_COLOR`); `Ansi` matches level ≥ 1 for the basic
/// colors used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ColorMode {
    Plain,
    Ansi,
}

impl ColorMode {
    /// `supports-color`'s decision order for the flags this module honours.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn detect() -> ColorMode {
        if let Some(v) = std::env::var_os("FORCE_COLOR") {
            let s = v.to_string_lossy();
            if s == "0" || s.eq_ignore_ascii_case("false") {
                return ColorMode::Plain;
            }
            return ColorMode::Ansi;
        }
        if std::env::var_os("NO_COLOR").is_some() {
            return ColorMode::Plain;
        }
        if std::env::var_os("TERM")
            .map(|t| t.to_string_lossy() == "dumb")
            .unwrap_or(false)
        {
            return ColorMode::Plain;
        }
        if std::env::var_os("CI")
            .map(|v| !v.to_string_lossy().eq_ignore_ascii_case("false"))
            .unwrap_or(false)
        {
            return ColorMode::Ansi;
        }
        if std::io::stdout().is_terminal() {
            ColorMode::Ansi
        } else {
            ColorMode::Plain
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum StyleOp {
    Dim,
    Italic,
    Green,
    Cyan,
    Yellow,
    Red,
    White,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl StyleOp {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn open(self) -> &'static str {
        match self {
            StyleOp::Dim => "\x1b[2m",
            StyleOp::Italic => "\x1b[3m",
            StyleOp::Green => "\x1b[32m",
            StyleOp::Cyan => "\x1b[36m",
            StyleOp::Yellow => "\x1b[33m",
            StyleOp::Red => "\x1b[31m",
            StyleOp::White => "\x1b[37m",
        }
    }

    fn close(self) -> &'static str {
        match self {
            StyleOp::Dim => "\x1b[22m",
            StyleOp::Italic => "\x1b[23m",
            // ansi-styles uses 39 as the closer for every basic color.
            StyleOp::Green | StyleOp::Cyan | StyleOp::Yellow | StyleOp::Red | StyleOp::White => {
                "\x1b[39m"
            }
        }
    }
}

/// A chainable chalk-style builder. `style.dim().italic().paint(text)` is
/// `chalk.dim.italic(text)`.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Style {
    mode: ColorMode,
    ops: Vec<StyleOp>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Style {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(mode: ColorMode) -> Self {
        Self {
            mode,
            ops: Vec::new(),
        }
    }

    fn with(&self, op: StyleOp) -> Self {
        let mut next = self.clone();
        next.ops.push(op);
        next
    }

    pub fn dim(&self) -> Self {
        self.with(StyleOp::Dim)
    }
    pub fn italic(&self) -> Self {
        self.with(StyleOp::Italic)
    }
    pub fn green(&self) -> Self {
        self.with(StyleOp::Green)
    }
    pub fn cyan(&self) -> Self {
        self.with(StyleOp::Cyan)
    }
    pub fn yellow(&self) -> Self {
        self.with(StyleOp::Yellow)
    }
    pub fn red(&self) -> Self {
        self.with(StyleOp::Red)
    }
    pub fn white(&self) -> Self {
        self.with(StyleOp::White)
    }

    /// Apply the chain to `text`, reproducing chalk's `applyStyle`:
    /// inner closers are replaced by openers when the payload already contains
    /// ESC, and multi-line payloads are closed/re-opened around each newline.
    pub fn paint(&self, text: &str) -> String {
        if self.mode == ColorMode::Plain || self.ops.is_empty() {
            return text.to_string();
        }
        if text.is_empty() {
            return String::new();
        }

        let open_all: String = self.ops.iter().map(|op| op.open()).collect();
        let close_all: String = self.ops.iter().rev().map(|op| op.close()).collect();

        let mut body = text.to_string();
        if body.contains('\x1b') {
            // Walk innermost → outermost, like chalk's styler parent chain.
            for op in self.ops.iter().rev() {
                body = body.replace(op.close(), op.open());
            }
        }

        if body.contains('\n') {
            return beg_lines(&body, &open_all, &close_all);
        }
        format!("{open_all}{body}{close_all}")
    }
}

/// Chalk's `stringEncaseCRLFWithFirstIndex`: each logical line is individually
/// wrapped, and `\r\n` is kept together (the `\r` belongs to the break).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn beg_lines(body: &str, open_all: &str, close_all: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len() + 8);
    let mut line_start = 0usize;
    let mut first = true;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            let crlf = idx > line_start && bytes[idx - 1] == b'\r';
            let line_end = if crlf { idx - 1 } else { idx };
            out.push_str(open_all);
            out.push_str(&body[line_start..line_end]);
            out.push_str(close_all);
            if crlf {
                out.push_str("\r\n");
            } else {
                out.push('\n');
            }
            line_start = idx + 1;
            first = false;
        }
        idx += 1;
    }
    if first {
        return body.to_string();
    }
    out.push_str(open_all);
    out.push_str(&body[line_start..]);
    out.push_str(close_all);
    out
}

// ---------------------------------------------------------------------------
// QR seam
// ---------------------------------------------------------------------------

/// Async `qrcode.toString(url)` seam (`bridgeUI.ts:37-40`). Implementations
/// return the non-empty lines in order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait QrGenerator: Send + Sync {
    fn generate(&self, url: &str) -> Result<Vec<String>, String>;
}

/// Default: no encoder available, so no lines. This is the same visible output
/// as legacy when generation fails (the failure path also skips rendering).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct NoQrGenerator;

impl QrGenerator for NoQrGenerator {
    fn generate(&self, _url: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
}

/// Test/diagnostic generator returning fixed lines.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StaticQr {
    pub lines: Vec<String>,
}

impl QrGenerator for StaticQr {
    fn generate(&self, _url: &str) -> Result<Vec<String>, String> {
        Ok(self.lines.clone())
    }
}

/// Generator that always fails, to exercise the legacy `catch` path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FailingQr {
    pub error: String,
}

impl QrGenerator for FailingQr {
    fn generate(&self, _url: &str) -> Result<Vec<String>, String> {
        Err(self.error.clone())
    }
}

// ---------------------------------------------------------------------------
// Logger state and options
// ---------------------------------------------------------------------------

/// Constructor options. Legacy is `{ verbose, write? }` (`bridgeUI.ts:42-46`);
/// the remaining fields are seams that replace process globals
/// (`process.stdout.columns`, `Date.now`, `process.env.USER_TYPE`,
/// `MACRO.VERSION`) and the async QR/timer machinery.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeUiOptions {
    pub verbose: bool,
    /// Sink for every `write(...)` call. Defaults to stdout.
    pub write: Arc<dyn Fn(&str) + Send + Sync>,
    /// Sink for `logForDebugging`. Defaults to a no-op.
    pub debug: Arc<dyn Fn(&str) + Send + Sync>,
    pub color_mode: ColorMode,
    /// Replaces `process.stdout.columns || 80`.
    pub columns: usize,
    /// Replaces `process.env.USER_TYPE` (the `[ANT-ONLY]` log line gate).
    pub user_type: Option<String>,
    /// Replaces `MACRO.VERSION`.
    pub version: String,
    /// Replaces `Date.now()` (tool-activity expiry).
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Replaces `new Date()` local `HH:MM:SS` in the log lines.
    pub timestamp: Arc<dyn Fn() -> String + Send + Sync>,
    pub qr_generator: Arc<dyn QrGenerator>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn default_write(text: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    if let Err(err) = stdout.write_all(text.as_bytes()) {
        // Report rather than silently drop the UI output.
        eprintln!("[bridge:ui] stdout write failed: {err}");
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn default_now_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i64,
        Err(err) => {
            // Pre-epoch clock: keep the logger usable but make it observable.
            eprintln!("[bridge:ui] system clock before UNIX_EPOCH: {err}");
            0
        }
    }
}

impl Default for BridgeUiOptions {
    fn default() -> Self {
        Self {
            verbose: false,
            write: Arc::new(default_write),
            debug: Arc::new(|_| {}),
            color_mode: ColorMode::detect(),
            columns: 80,
            user_type: std::env::var("USER_TYPE").ok(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            now_ms: Arc::new(default_now_ms),
            timestamp: Arc::new(timestamp),
            qr_generator: Arc::new(NoQrGenerator),
        }
    }
}

impl BridgeUiOptions {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
            ..Self::default()
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct State {
    status_line_count: i64,
    current_state: StatusState,
    current_state_text: String,
    repo_name: String,
    branch: String,
    debug_log_path: String,
    connect_url: String,
    cached_ingress_url: String,
    cached_environment_id: String,
    active_session_url: Option<String>,
    qr_lines: Vec<String>,
    qr_visible: bool,
    last_tool_summary: Option<String>,
    last_tool_time: i64,
    session_active: usize,
    session_max: f64,
    spawn_mode_display: Option<SpawnMode>,
    spawn_mode: SpawnMode,
    /// Insertion-ordered; JS `Map` semantics (updating an existing key keeps its
    /// position).
    session_display_info: Vec<(String, SessionDisplayInfo)>,
    connecting_timer_active: bool,
    connecting_tick: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            status_line_count: 0,
            current_state: StatusState::Idle,
            // `bridgeUI.ts:54`
            current_state_text: "Ready".to_string(),
            repo_name: String::new(),
            branch: String::new(),
            debug_log_path: String::new(),
            connect_url: String::new(),
            cached_ingress_url: String::new(),
            cached_environment_id: String::new(),
            active_session_url: None,
            qr_lines: Vec::new(),
            qr_visible: false,
            last_tool_summary: None,
            last_tool_time: 0,
            session_active: 0,
            // `bridgeUI.ts:75`
            session_max: 1.0,
            spawn_mode_display: None,
            spawn_mode: SpawnMode::SingleSession,
            session_display_info: Vec::new(),
            connecting_timer_active: false,
            connecting_tick: 0,
        }
    }
}

/// Terminal status/UI logger — the Rust equivalent of the object returned by
/// `createBridgeLogger` (`bridgeUI.ts:42-530`).
///
/// Methods take `&self` and guard their state with a `Mutex`, matching the
/// `bridge_main::BridgeLogger` trait shape (`&self + Send + Sync`) so wiring is
/// a delegation impl. Callbacks (`write`, `debug`, `qr_generator`) must not
/// re-enter this logger.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeUiLogger {
    verbose: bool,
    write: Arc<dyn Fn(&str) + Send + Sync>,
    debug: Arc<dyn Fn(&str) + Send + Sync>,
    style: Style,
    columns: usize,
    user_type: Option<String>,
    version: String,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    timestamp: Arc<dyn Fn() -> String + Send + Sync>,
    qr_generator: Arc<dyn QrGenerator>,
    state: Mutex<State>,
}

/// `createBridgeLogger` (`bridgeUI.ts:42`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_bridge_logger(options: BridgeUiOptions) -> BridgeUiLogger {
    BridgeUiLogger::new(options)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BridgeUiLogger {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(options: BridgeUiOptions) -> Self {
        Self {
            verbose: options.verbose,
            write: options.write,
            debug: options.debug,
            style: Style::new(options.color_mode),
            columns: options.columns,
            user_type: options.user_type,
            version: options.version,
            now_ms: options.now_ms,
            timestamp: options.timestamp,
            qr_generator: options.qr_generator,
            state: Mutex::new(State::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("bridge_ui: state mutex poisoned by a panicking callback")
    }

    // -- internal helpers (`bridgeUI.ts:90-292`) ---------------------------

    /// `countVisualLines` with the configured terminal width.
    fn count_visual_lines(&self, text: &str) -> i64 {
        count_visual_lines(text, self.columns)
    }

    /// `writeStatus` (`bridgeUI.ts:118-121`).
    fn write_status(&self, state: &mut State, text: &str) {
        (self.write)(text);
        state.status_line_count += self.count_visual_lines(text);
    }

    /// `clearStatusLines` (`bridgeUI.ts:124-131`).
    fn clear_status_lines(&self, state: &mut State) {
        if state.status_line_count <= 0 {
            return;
        }
        (self.debug)(&format!(
            "[bridge:ui] clearStatusLines count={}",
            state.status_line_count
        ));
        (self.write)(&format!("\x1b[{}A", state.status_line_count));
        (self.write)("\x1b[J");
        state.status_line_count = 0;
    }

    /// `printLog` (`bridgeUI.ts:134-137`).
    fn print_log(&self, state: &mut State, line: &str) {
        self.clear_status_lines(state);
        (self.write)(line);
    }

    /// `regenerateQr` (`bridgeUI.ts:140-149`). No render here; see the module
    /// docs for why the async `.then(renderStatusLine)` is folded into the
    /// explicit renders.
    fn regenerate_qr(&self, state: &mut State, url: &str) {
        match self.qr_generator.generate(url) {
            Ok(lines) => state.qr_lines = lines,
            Err(err) => (self.debug)(&format!("QR code generation failed: {err}")),
        }
    }

    /// `renderConnectingLine` (`bridgeUI.ts:152-167`).
    fn render_connecting_line(&self, state: &mut State) {
        self.clear_status_lines(state);

        let frame = BRIDGE_SPINNER_FRAMES[state.connecting_tick % BRIDGE_SPINNER_FRAMES.len()];
        let mut suffix = String::new();
        if !state.repo_name.is_empty() {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.repo_name));
        }
        if !state.branch.is_empty() {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.branch));
        }
        let line = format!(
            "{} {}{suffix}\n",
            self.style.yellow().paint(frame),
            self.style.yellow().paint("Connecting")
        );
        self.write_status(state, &line);
    }

    /// `renderStatusLine` (`bridgeUI.ts:188-292`).
    fn render_status_line(&self, state: &mut State) {
        if matches!(
            state.current_state,
            StatusState::Reconnecting | StatusState::Failed
        ) {
            // Handled by updateReconnectingStatus / updateFailedStatus. Return
            // before clearing so toggleQr / setSpawnModeDisplay don't blank
            // these states.
            return;
        }

        self.clear_status_lines(state);

        let is_idle = state.current_state == StatusState::Idle;

        if state.qr_visible {
            let qr_lines = state.qr_lines.clone();
            for line in &qr_lines {
                let rendered = format!("{}\n", self.style.dim().paint(line));
                self.write_status(state, &rendered);
            }
        }

        let indicator = BRIDGE_READY_INDICATOR;
        let state_text = if is_idle {
            self.style.green().paint(&state.current_state_text)
        } else {
            self.style.cyan().paint(&state.current_state_text)
        };
        let indicator_text = if is_idle {
            self.style.green().paint(indicator)
        } else {
            self.style.cyan().paint(indicator)
        };

        let mut suffix = String::new();
        if !state.repo_name.is_empty() {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.repo_name));
        }
        // In worktree mode each session gets its own branch, so showing the
        // bridge's branch would be misleading (`bridgeUI.ts:218-222`).
        if !state.branch.is_empty() && state.spawn_mode != SpawnMode::Worktree {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.branch));
        }

        if self.user_type.as_deref() == Some("ant") && !state.debug_log_path.is_empty() {
            let line = format!(
                "{} {}\n",
                self.style.yellow().paint("[ANT-ONLY] Logs:"),
                self.style.dim().paint(&state.debug_log_path)
            );
            self.write_status(state, &line);
        }

        let line = format!("{indicator_text} {state_text}{suffix}\n");
        self.write_status(state, &line);

        // Session count and per-session list (multi-session mode only).
        if state.session_max > 1.0 {
            let mode_hint = if state.spawn_mode == SpawnMode::Worktree {
                "New sessions will be created in an isolated worktree"
            } else {
                "New sessions will be created in the current directory"
            };
            let capacity = format!(
                "Capacity: {}/{} \u{00b7} {mode_hint}",
                state.session_active,
                js_number(state.session_max)
            );
            let line = format!("    {}\n", self.style.dim().paint(&capacity));
            self.write_status(state, &line);

            let sessions = state.session_display_info.clone();
            for (_, info) in &sessions {
                let title_text = match &info.title {
                    Some(title) => truncate_prompt(title, 35),
                    None => self.style.dim().paint("Attached"),
                };
                let title_linked = wrap_with_osc8_link(&title_text, &info.url);
                let show_act = match &info.activity {
                    Some(act) => !matches!(
                        act.kind,
                        SessionActivityType::Result | SessionActivityType::Error
                    ),
                    None => false,
                };
                let act_text = if show_act {
                    let summary = truncate_prompt(&info.activity.as_ref().unwrap().summary, 40);
                    self.style.dim().paint(&format!(" {summary}"))
                } else {
                    String::new()
                };
                let line = format!("    {title_linked}{act_text}\n");
                self.write_status(state, &line);
            }
        }

        // Mode line for spawn modes with a single slot (or true single-session
        // mode) (`bridgeUI.ts:256-264`).
        if state.session_max == 1.0 {
            let mode_text = match state.spawn_mode {
                SpawnMode::SingleSession => {
                    "Single session \u{00b7} exits when complete".to_string()
                }
                SpawnMode::Worktree => format!(
                    "Capacity: {}/1 \u{00b7} New sessions will be created in an isolated worktree",
                    state.session_active
                ),
                SpawnMode::SameDir => format!(
                    "Capacity: {}/1 \u{00b7} New sessions will be created in the current directory",
                    state.session_active
                ),
            };
            let line = format!("    {}\n", self.style.dim().paint(&mode_text));
            self.write_status(state, &line);
        }

        // Tool activity line for single-session mode (`bridgeUI.ts:266-274`).
        if state.session_max == 1.0 && !is_idle {
            if let Some(summary) = &state.last_tool_summary {
                let now = (self.now_ms)();
                if now - state.last_tool_time < TOOL_DISPLAY_EXPIRY_MS {
                    let line = format!(
                        "  {}\n",
                        self.style.dim().paint(&truncate_prompt(summary, 60))
                    );
                    self.write_status(state, &line);
                }
            }
        }

        let url = state
            .active_session_url
            .clone()
            .unwrap_or_else(|| state.connect_url.clone());
        if !url.is_empty() {
            self.write_status(state, "\n");
            let footer_text = if is_idle {
                build_idle_footer_text(&url)
            } else {
                build_active_footer_text(&url)
            };
            let qr_hint = if state.qr_visible {
                self.style
                    .dim()
                    .italic()
                    .paint("space to hide QR code")
                    .to_string()
            } else {
                self.style
                    .dim()
                    .italic()
                    .paint("space to show QR code")
                    .to_string()
            };
            let toggle_hint = if state.spawn_mode_display.is_some() {
                self.style
                    .dim()
                    .italic()
                    .paint(" \u{00b7} w to toggle spawn mode")
            } else {
                String::new()
            };
            let line = format!("{}\n", self.style.dim().paint(&footer_text));
            self.write_status(state, &line);
            let line = format!("{qr_hint}{toggle_hint}\n");
            self.write_status(state, &line);
        }
    }

    /// `startConnecting` (`bridgeUI.ts:170-177`), minus the interval. The host
    /// drives frames through [`Self::tick_connecting`].
    pub fn start_connecting(&self) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        self.render_connecting_line(&mut state);
        state.connecting_timer_active = true;
    }

    /// One interval tick: increments the frame counter, then renders
    /// (`bridgeUI.ts:173-176`).
    pub fn tick_connecting(&self) {
        let mut state = self.lock();
        state.connecting_tick += 1;
        self.render_connecting_line(&mut state);
    }

    /// `stopConnecting` (`bridgeUI.ts:180-185`).
    pub fn stop_connecting(&self) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
    }

    fn stop_connecting_locked(&self, state: &mut State) {
        state.connecting_timer_active = false;
    }

    // -- public BridgeLogger surface ---------------------------------------

    /// `printBanner` (`bridgeUI.ts:295-320`).
    pub fn print_banner(&self, config: &BridgeConfig, environment_id: &str) {
        let connect_url =
            build_bridge_connect_url(environment_id, Some(&config.session_ingress_url));
        {
            let mut state = self.lock();
            state.cached_ingress_url = config.session_ingress_url.clone();
            state.cached_environment_id = environment_id.to_string();
            state.connect_url = connect_url.clone();
            self.regenerate_qr(&mut state, &connect_url);
        }

        if self.verbose {
            (self.write)(&format!(
                "{} v{}\n",
                self.style.dim().paint("Remote Control"),
                self.version
            ));
        }
        if self.verbose {
            if config.spawn_mode != SpawnMode::SingleSession {
                (self.write)(&format!(
                    "{}{}\n",
                    self.style.dim().paint("Spawn mode: "),
                    config.spawn_mode
                ));
                (self.write)(&format!(
                    "{}{}\n",
                    self.style.dim().paint("Max concurrent sessions: "),
                    js_number(config.max_sessions)
                ));
            }
            (self.write)(&format!(
                "{}{environment_id}\n",
                self.style.dim().paint("Environment ID: ")
            ));
        }
        if config.sandbox {
            (self.write)(&format!(
                "{}{}\n",
                self.style.dim().paint("Sandbox: "),
                self.style.green().paint("Enabled")
            ));
        }
        (self.write)("\n");

        self.start_connecting();
    }

    /// `logSessionStart` (`bridgeUI.ts:322-330`).
    pub fn log_session_start(&self, session_id: &str, prompt: &str) {
        if !self.verbose {
            return;
        }
        let short = truncate_prompt(prompt, 80);
        let line = format!(
            "{} Session started: {} ({})\n",
            self.style.dim().paint(&format!("[{}]", (self.timestamp)())),
            self.style.white().paint(&format!("\"{short}\"")),
            self.style.dim().paint(session_id)
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logSessionComplete` (`bridgeUI.ts:332-337`).
    pub fn log_session_complete(&self, session_id: &str, duration_ms: f64) {
        let line = format!(
            "{} Session {} ({}) {}\n",
            self.style.dim().paint(&format!("[{}]", (self.timestamp)())),
            self.style.green().paint("completed"),
            format_duration(duration_ms),
            self.style.dim().paint(session_id)
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logSessionFailed` (`bridgeUI.ts:339-344`).
    pub fn log_session_failed(&self, session_id: &str, error: &str) {
        let line = format!(
            "{} Session {}: {error} {}\n",
            self.style.dim().paint(&format!("[{}]", (self.timestamp)())),
            self.style.red().paint("failed"),
            self.style.dim().paint(session_id)
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logStatus` (`bridgeUI.ts:346-348`).
    pub fn log_status(&self, message: &str) {
        let line = format!(
            "{} {message}\n",
            self.style.dim().paint(&format!("[{}]", (self.timestamp)()))
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logVerbose` (`bridgeUI.ts:350-354`).
    pub fn log_verbose(&self, message: &str) {
        if !self.verbose {
            return;
        }
        let line = format!(
            "{}\n",
            self.style
                .dim()
                .paint(&format!("[{}] {message}", (self.timestamp)()))
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logError` (`bridgeUI.ts:356-358`).
    pub fn log_error(&self, message: &str) {
        let line = format!(
            "{}\n",
            self.style
                .red()
                .paint(&format!("[{}] Error: {message}", (self.timestamp)()))
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `logReconnected` (`bridgeUI.ts:360-365`).
    pub fn log_reconnected(&self, disconnected_ms: f64) {
        let line = format!(
            "{} {} after {}\n",
            self.style.dim().paint(&format!("[{}]", (self.timestamp)())),
            self.style.green().paint("Reconnected"),
            format_duration(disconnected_ms)
        );
        let mut state = self.lock();
        self.print_log(&mut state, &line);
    }

    /// `setRepoInfo` (`bridgeUI.ts:367-370`).
    pub fn set_repo_info(&self, repo: &str, branch_name: &str) {
        let mut state = self.lock();
        state.repo_name = repo.to_string();
        state.branch = branch_name.to_string();
    }

    /// `setDebugLogPath` (`bridgeUI.ts:372-374`).
    pub fn set_debug_log_path(&self, path: &str) {
        let mut state = self.lock();
        state.debug_log_path = path.to_string();
    }

    /// `updateIdleStatus` (`bridgeUI.ts:376-386`).
    pub fn update_idle_status(&self) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        state.current_state = StatusState::Idle;
        state.current_state_text = "Ready".to_string();
        state.last_tool_summary = None;
        state.last_tool_time = 0;
        state.active_session_url = None;
        let connect_url = state.connect_url.clone();
        self.regenerate_qr(&mut state, &connect_url);
        self.render_status_line(&mut state);
    }

    /// `setAttached` (`bridgeUI.ts:388-405`).
    pub fn set_attached(&self, session_id: &str) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        state.current_state = StatusState::Attached;
        state.current_state_text = "Connected".to_string();
        state.last_tool_summary = None;
        state.last_tool_time = 0;
        // Multi-session keeps the footer/QR on the environment connect URL so
        // users can spawn more sessions; per-session links live in the list.
        if state.session_max <= 1.0 {
            let url = build_bridge_session_url(
                session_id,
                &state.cached_environment_id,
                Some(&state.cached_ingress_url),
            );
            state.active_session_url = Some(url.clone());
            self.regenerate_qr(&mut state, &url);
        }
        self.render_status_line(&mut state);
    }

    /// `updateReconnectingStatus` (`bridgeUI.ts:407-425`).
    pub fn update_reconnecting_status(&self, delay_str: &str, elapsed_str: &str) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        self.clear_status_lines(&mut state);
        state.current_state = StatusState::Reconnecting;

        if state.qr_visible {
            let qr_lines = state.qr_lines.clone();
            for line in &qr_lines {
                let rendered = format!("{}\n", self.style.dim().paint(line));
                self.write_status(&mut state, &rendered);
            }
        }

        let frame = BRIDGE_SPINNER_FRAMES[state.connecting_tick % BRIDGE_SPINNER_FRAMES.len()];
        state.connecting_tick += 1;
        let line = format!(
            "{} {} {} {} {} {}\n",
            self.style.yellow().paint(frame),
            self.style.yellow().paint("Reconnecting"),
            self.style.dim().paint("\u{00b7}"),
            self.style.dim().paint(&format!("retrying in {delay_str}")),
            self.style.dim().paint("\u{00b7}"),
            self.style
                .dim()
                .paint(&format!("disconnected {elapsed_str}"))
        );
        self.write_status(&mut state, &line);
    }

    /// `updateFailedStatus` (`bridgeUI.ts:427-448`).
    pub fn update_failed_status(&self, error: &str) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        self.clear_status_lines(&mut state);
        state.current_state = StatusState::Failed;

        let mut suffix = String::new();
        if !state.repo_name.is_empty() {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.repo_name));
        }
        if !state.branch.is_empty() {
            suffix.push_str(&self.style.dim().paint(DOT_SEP));
            suffix.push_str(&self.style.dim().paint(&state.branch));
        }

        let line = format!(
            "{} {}{suffix}\n",
            self.style.red().paint(BRIDGE_FAILED_INDICATOR),
            self.style.red().paint("Remote Control Failed")
        );
        self.write_status(&mut state, &line);
        let line = format!("{}\n", self.style.dim().paint(FAILED_FOOTER_TEXT));
        self.write_status(&mut state, &line);

        if !error.is_empty() {
            let line = format!("{}\n", self.style.red().paint(error));
            self.write_status(&mut state, &line);
        }
    }

    /// `updateSessionStatus` (`bridgeUI.ts:450-462`). `_session_id`, `_elapsed`
    /// and `_trail` are unused in legacy too.
    pub fn update_session_status(
        &self,
        _session_id: &str,
        _elapsed: &str,
        activity: &SessionActivity,
        _trail: &[String],
    ) {
        let mut state = self.lock();
        if activity.kind == SessionActivityType::ToolStart {
            state.last_tool_summary = Some(activity.summary.clone());
            state.last_tool_time = (self.now_ms)();
        }
        self.render_status_line(&mut state);
    }

    /// `clearStatus` (`bridgeUI.ts:464-467`).
    pub fn clear_status(&self) {
        let mut state = self.lock();
        self.stop_connecting_locked(&mut state);
        self.clear_status_lines(&mut state);
    }

    /// `toggleQr` (`bridgeUI.ts:469-472`).
    pub fn toggle_qr(&self) {
        let mut state = self.lock();
        state.qr_visible = !state.qr_visible;
        self.render_status_line(&mut state);
    }

    /// `updateSessionCount` (`bridgeUI.ts:474-482`). Deliberately does not
    /// render; the status ticker picks the values up.
    pub fn update_session_count(&self, active: usize, max: f64, mode: SpawnMode) {
        let mut state = self.lock();
        if state.session_active == active && state.session_max == max && state.spawn_mode == mode {
            return;
        }
        state.session_active = active;
        state.session_max = max;
        state.spawn_mode = mode;
    }

    /// `setSpawnModeDisplay` (`bridgeUI.ts:484-492`). Legacy's `null` is
    /// `None`; `SpawnMode::SingleSession` is never passed by the host.
    pub fn set_spawn_mode_display(&self, mode: Option<SpawnMode>) {
        let mut state = self.lock();
        if state.spawn_mode_display == mode {
            return;
        }
        state.spawn_mode_display = mode;
        // Also sync the #21118-added spawnMode so the next render shows the
        // correct mode hint + branch visibility.
        if let Some(mode) = mode {
            state.spawn_mode = mode;
        }
    }

    /// `addSession` (`bridgeUI.ts:494-496`).
    pub fn add_session(&self, session_id: &str, url: &str) {
        let mut state = self.lock();
        let info = SessionDisplayInfo {
            title: None,
            url: url.to_string(),
            activity: None,
        };
        if let Some(entry) = state
            .session_display_info
            .iter_mut()
            .find(|(id, _)| id == session_id)
        {
            entry.1 = info;
        } else {
            state
                .session_display_info
                .push((session_id.to_string(), info));
        }
    }

    /// `updateSessionActivity` (`bridgeUI.ts:498-502`).
    pub fn update_session_activity(&self, session_id: &str, activity: &SessionActivity) {
        let mut state = self.lock();
        if let Some(entry) = state
            .session_display_info
            .iter_mut()
            .find(|(id, _)| id == session_id)
        {
            entry.1.activity = Some(activity.clone());
        }
    }

    /// `setSessionTitle` (`bridgeUI.ts:504-517`).
    pub fn set_session_title(&self, session_id: &str, title: &str) {
        let mut state = self.lock();
        let session_max = state.session_max;
        let Some(entry) = state
            .session_display_info
            .iter_mut()
            .find(|(id, _)| id == session_id)
        else {
            return;
        };
        entry.1.title = Some(title.to_string());
        // Guard against reconnecting/failed: renderStatusLine clears then
        // returns early for those states, which would erase the spinner/error.
        if matches!(
            state.current_state,
            StatusState::Reconnecting | StatusState::Failed
        ) {
            return;
        }
        if session_max == 1.0 {
            state.current_state = StatusState::Titled;
            state.current_state_text = truncate_prompt(title, 40);
        }
        self.render_status_line(&mut state);
    }

    /// `removeSession` (`bridgeUI.ts:519-521`).
    pub fn remove_session(&self, session_id: &str) {
        let mut state = self.lock();
        state
            .session_display_info
            .retain(|(id, _)| id != session_id);
    }

    /// `refreshDisplay` (`bridgeUI.ts:523-528`).
    pub fn refresh_display(&self) {
        let mut state = self.lock();
        if matches!(
            state.current_state,
            StatusState::Reconnecting | StatusState::Failed
        ) {
            return;
        }
        self.render_status_line(&mut state);
    }
}




































































































































































































































































































































































































































































































































































































































































































































 
