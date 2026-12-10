//! Port of `src/utils/computerUse/setup.ts`.
//!
//! This is the reachable entry point for the computer-use surface. Legacy's
//! `setupComputerUseMCP()` (`setup.ts:20-53`) is the single function the main
//! CLI calls to turn the feature on: it builds the dynamic MCP server config
//! (`mcp__computer-use__*`) and the `allowedTools` list that the tool
//! descriptions and the permission bypass are keyed off.
//!
//! ## Gate — this file is *live*, not parity-dead
//!
//! Legacy gates the call site, not this function: `main.tsx:1616-1634` imports
//! `setupComputerUseMCP` and calls it only inside
//! `if (feature('CHICAGO_MCP')) { if (getChicagoEnabled()) { ... } }`. The
//! literal `CHICAGO_MCP` (`cli.tsx:86`, `main.tsx:1483`, `config.ts:641`) is a
//! `bun:bundle` build-time macro; a plain `bun run ./src/bootstrap-entry.ts`
//! expands every one of the 87 feature literals to `false` (measured:
//! `.tmp-vim-probe/feature-all-gates-probe.ts` → `total 87, truthy []`), so the
//! restored TypeScript tree runs the CLI **without** computer use. `win32.rs` is
//! the only backend left in this Windows-only port: the darwin and linux
//! back-ends were deleted with the non-Windows targets (round 120), so `win32`
//! is the single backend that gate feeds, and this seam is still unwired.
//!
//! Whether the shipped bundle flips `CHICAGO_MCP` on is a build-time decision
//! that is not in this source tree (`package.json` defines no features), so the
//! Rust port reproduces the *runtime* decision it can observe: the config +
//! tool list are built here, and the caller supplies the gate. This mirrors the
//! `gates.rs` design, where the GrowthBook value is injected rather than read.

use crate::computer_use::common::{COMPUTER_USE_MCP_SERVER_NAME, cli_cu_capabilities};
use crate::computer_use::gates::{CoordinateMode, get_chicago_coordinate_mode};
use crate::computer_use::tool_definitions::{ToolCapabilities, build_computer_use_tools};
use crate::mcp::legacy_tool_name;

/// `setup.ts:32-44` — one entry of the returned `mcpConfig`; legacy's
/// `ScopedMcpServerConfig` for the `type: 'stdio'` branch. `command`/`args` are
/// **never spawned** (`setup.ts:31` — `client.ts` intercepts the server by name
/// and uses the in-process server), so the value only needs the shape the
/// config loader expects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedMcpServerConfig {
    pub name: String,
    pub transport_type: &'static str,
    pub command: String,
    pub args: Vec<String>,
    pub scope: &'static str,
}

/// `setup.ts:20-53` — the return shape: the dynamic MCP config map plus the
/// fully-qualified tool names pushed into `allowedTools`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerUseSetup {
    pub mcp_config: Vec<ScopedMcpServerConfig>,
    pub allowed_tools: Vec<String>,
}

/// `isInBundledMode()` (`bundledMode.ts:20-25`): true only for a Bun-compiled
/// standalone executable with embedded files. The Rust binary is a native
/// executable, not a Bun bundle, so this is the `false` arm — the same value a
/// `bun run` source launch takes (`process.versions.bun` is set but
/// `Bun.embeddedFiles` is empty).
pub fn is_in_bundled_mode() -> bool {
    false
}

/// `setup.ts:32-44` — the `args` array: a bare `--computer-use-mcp` in bundled
/// mode, else `<cli.js> --computer-use-mcp`. Legacy's first element is
/// `join(dirname(import.meta.url), '..', 'cli.js')`; this is the sibling of the
/// running executable. Inert (never spawned), carried for shape parity.
fn script_args(bundled: bool) -> Vec<String> {
    if bundled {
        vec!["--computer-use-mcp".to_owned()]
    } else {
        let cli_js = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("cli.js")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "cli.js".to_owned());
        vec![cli_js, "--computer-use-mcp".to_owned()]
    }
}

/// Pure core of [`setup_computer_use_mcp`], so the tool list and config are
/// testable without touching the process-global coordinate-mode gate.
///
/// `caps` is `executor.executor.capabilities` (`mcpServer.ts:270`). It has no
/// `teachMode` field here — legacy's `capabilities` spread (`executor.ts:400-403`)
/// adds only `hostBundleId`, so `caps.teachMode` is `undefined` and
/// `buildComputerUseTools` emits the 24 base tools (`tools.ts:569`, teach off).
pub fn build_setup(
    caps: ToolCapabilities,
    coordinate_mode: CoordinateMode,
    bundled: bool,
) -> ComputerUseSetup {
    // `setup.ts:20-24` — build the tools, then map each name through
    // `buildMcpToolName(SERVER_NAME, name)`.
    let tools = build_computer_use_tools(&caps, coordinate_mode, None);
    let allowed_tools = tools
        .iter()
        .map(|t| legacy_tool_name(COMPUTER_USE_MCP_SERVER_NAME, &t.name))
        .collect();

    // `setup.ts:32-44` — the one stdio entry, scope `dynamic`.
    let mcp_config = vec![ScopedMcpServerConfig {
        name: COMPUTER_USE_MCP_SERVER_NAME.to_owned(),
        transport_type: "stdio",
        command: std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "codeness".to_owned()),
        args: script_args(bundled),
        scope: "dynamic",
    }];

    ComputerUseSetup {
        mcp_config,
        allowed_tools,
    }
}

/// `setupComputerUseMCP()` (`setup.ts:20-53`) — the live entry point. Reads the
/// frozen coordinate-mode gate exactly as legacy does
/// (`setup.ts:23` → `getChicagoCoordinateMode()`) and the bundled-mode check,
/// then delegates to [`build_setup`].
pub fn setup_computer_use_mcp() -> ComputerUseSetup {
    let capabilities = cli_cu_capabilities(None);
    build_setup(
        ToolCapabilities::new(
            capabilities.screenshot_filtering,
            capabilities.platform,
            // `executor.ts:400-403` does not set `teachMode`; falsy.
            false,
        ),
        get_chicago_coordinate_mode(),
        is_in_bundled_mode(),
    )
}






















































































 
