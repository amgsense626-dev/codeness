//! Port of `src/utils/computerUse/common.ts`.
//!
//! Constants shared by every computer-use surface, plus the terminal-bundle-id
//! detection that lets the CLI pass a *surrogate host* to the macOS native
//! layer (a terminal has no window, so the package's real host checks would
//! otherwise be dead code).

use crate::mcp::normalize_name_for_mcp;

/// `common.ts:4` — the MCP server name the CU tools are advertised under.
pub const COMPUTER_USE_MCP_SERVER_NAME: &str = "computer-use";

/// `common.ts:13` — sentinel bundle id for the frontmost gate. Claude Code is a
/// terminal: it has no window, so this never matches a real
/// `NSWorkspace.frontmostApplication`.
pub const CLI_HOST_BUNDLE_ID: &str = "com.anthropic.claude-code.cli-no-window";

/// `common.ts:21-28` — fallback `env.terminal` -> bundleId map for when
/// `__CFBundleIdentifier` is unset. Linux entries (konsole, gnome-terminal,
/// xterm) are deliberately absent since `createCliExecutor` was darwin-guarded
/// when this table was written.
const TERMINAL_BUNDLE_ID_FALLBACK: &[(&str, &str)] = &[
    ("iTerm.app", "com.googlecode.iterm2"),
    ("Apple_Terminal", "com.apple.Terminal"),
    ("ghostty", "com.mitchellh.ghostty"),
    ("kitty", "net.kovidgoyal.kitty"),
    ("WarpTerminal", "dev.warp.Warp-Stable"),
    ("vscode", "com.microsoft.VSCode"),
];

/// `common.ts:54-57` — static capabilities. On the Windows-only build the
/// platform is always Windows and screenshot filtering is always `'none'`
/// (native filtering only exists on darwin).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliCuCapabilities {
    pub screenshot_filtering: ScreenshotFiltering,
    pub platform: CuPlatform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotFiltering {
    None,
}

impl ScreenshotFiltering {
    pub fn as_str(self) -> &'static str {
        "none"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CuPlatform {
    Windows,
}

impl CuPlatform {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        "windows"
    }
}

/// Windows-only: capabilities are always the Windows answer.
pub fn cli_cu_capabilities(_platform: Option<CuPlatform>) -> CliCuCapabilities {
    CliCuCapabilities {
        screenshot_filtering: ScreenshotFiltering::None,
        platform: CuPlatform::Windows,
    }
}

/// Always Windows on this build.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn current_platform() -> CuPlatform {
    CuPlatform::Windows
}

/// Anything unrecognized is Windows on this build.
pub fn platform_from_str(_raw: &str) -> CuPlatform {
    CuPlatform::Windows
}

/// `common.ts:43-47` — bundle id of the terminal emulator we are running
/// inside, or `None` when undetectable (ssh, cleared env, unknown terminal).
///
/// Reads `__CFBundleIdentifier` first (exact, no lookup); otherwise falls back
/// to the legacy `env.terminal`, which is the memoized `detectTerminal()` chain
/// in `src/utils/env.ts:143-242` — ported already as
/// [`crate::commands::detect_terminal`].
pub fn get_terminal_bundle_id() -> Option<String> {
    get_terminal_bundle_id_from(
        std::env::var("__CFBundleIdentifier").ok().as_deref(),
        crate::commands::detect_terminal().as_deref(),
    )
}

/// Pure half of [`get_terminal_bundle_id`], so the precedence and the table are
/// testable without mutating the process environment.
pub fn get_terminal_bundle_id_from(
    cf_bundle_id: Option<&str>,
    terminal: Option<&str>,
) -> Option<String> {
    // `common.ts:44-45` — an empty string is falsy in JS, so it falls through
    // to the table rather than being returned as a bundle id.
    if let Some(id) = cf_bundle_id.filter(|v| !v.is_empty()) {
        return Some(id.to_owned());
    }
    let terminal = terminal.unwrap_or("");
    TERMINAL_BUNDLE_ID_FALLBACK
        .iter()
        .find(|(key, _)| *key == terminal)
        .map(|(_, value)| (*value).to_owned())
}

/// `common.ts:59-61` — `isComputerUseMCPServer`.
pub fn is_computer_use_mcp_server(name: &str) -> bool {
    normalize_name_for_mcp(name) == COMPUTER_USE_MCP_SERVER_NAME
}

























































































 
