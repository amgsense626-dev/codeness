//! Port of `src/utils/computerUse/mcpServer.ts`.
//!
//! This is the **reachable entry point for the `computer_use::app_names`
//! module**: legacy's only importer of `appNames.ts` is this file
//! (`mcpServer.ts:14` imports `filterAppsForDescription`), reached through
//! `tryGetInstalledAppNames` (`mcpServer.ts:25-44`).
//!
//! ## The two faces of the server
//!
//! - `createComputerUseMcpServerForCli` (`mcpServer.ts:60-78`) constructs the
//!   in-process MCP server. Legacy delegates the `Server` object and the stub
//!   CallTool handler to the `@ant/computer-use-mcp` package and then
//!   **replaces** the `ListTools` handler with one that lists the 24
//!   `mcp__computer-use__*` tools whose `request_access` description carries the
//!   installed-app hint (`mcpServer.ts:73-75`). Real dispatch goes through
//!   `wrapper.tsx`'s `.call()` override, which the Rust port binds in
//!   `ComputerUseInProcessClient::invoke` over
//!   [`dispatch_tool_call`](crate::computer_use::dispatch::dispatch_tool_call).
//!   The eager, observable product of the ListTools handler is
//!   [`ComputerUseMcpServer::list_tools`].
//! - `runComputerUseMcpServer` (`mcpServer.ts:85-106`) is the `--computer-use-mcp`
//!   stdio subprocess entry: build the server, connect stdio, exit on stdin
//!   close. The subprocess wiring (transport loop, `process.stdin` end/error
//!   handlers, analytics flush) lives in `cli.tsx`/`main.rs`, which are
//!   orchestrator-contended, so [`ComputerUseMcpSubprocessHandoff`] returns what
//!   those call sites need and the connect/exit loop is handed back as a hunk.
//!
//! ## Injection boundary
//!
//! The host adapter the CLI singleton provides (`getComputerUseHostAdapter`,
//! `hostAdapter.ts:38-70`) is modelled as the [`ComputerUseMcpHost`] trait: the
//! three accessors this file reads (`executor.listInstalledApps`,
//! `executor.capabilities`, `isDisabled`) go through the seam, so the whole file
//! runs against a recording fake and never touches a desktop.
//!
//! The coordinate mode is injected too: `create` reads the process-frozen gate
//! once (`gates.rs:52-59`) and delegates to `with_coordinate_mode`, which is
//! what a test calls with a literal. Constructing a server therefore never
//! writes the process-global frozen slot outside the production path.

use std::sync::Arc;

use crate::computer_use::app_names::{InstalledAppLike, filter_apps_for_description};
use crate::computer_use::common::CliCuCapabilities;
use crate::computer_use::dispatch::dispatch_tool_call;
use crate::computer_use::error_message;
use crate::computer_use::executor::ComputerExecutor;
use crate::computer_use::gates::{CoordinateMode, get_chicago_coordinate_mode};
use crate::computer_use::seams::{InstalledApp, Shell, Sleep};
use crate::computer_use::tool_definitions::{
    ToolCapabilities, build_computer_use_tools, to_mcp_json,
};
use crate::computer_use::wrapper::{
    CuContentBlock, SessionContext, WrapperDispatcher, bind_session_context,
};
use crate::tools::ToolDefinition;
use serde_json::Value;

/// `mcpServer.ts:18` — the 1s budget for app enumeration. Fails soft: if it is
/// exceeded the tool description simply omits the installed-app list. Resolution
/// at call time is unaffected.
pub const APP_ENUM_TIMEOUT_MS: u64 = 1000;

/// The host-adapter surface the MCP server reads.
///
/// `hostAdapter.ts:38-70`'s object narrowed to the three accessors
/// `mcpServer.ts` consumes. `list_installed_apps` is `executor.listInstalledApps`
/// (`mcpServer.ts:27`), `capabilities` is `adapter.executor.capabilities`
/// (`mcpServer.ts:69`), and `is_disabled` is `adapter.isDisabled`
/// (`mcpServer.ts:74` → `!getChicagoEnabled()`).
pub trait ComputerUseMcpHost: Send + Sync {
    fn list_installed_apps(&self) -> Result<Vec<InstalledApp>, String>;
    fn capabilities(&self) -> CliCuCapabilities;
    fn is_disabled(&self) -> bool;
}

/// `mcpServer.ts:27-43` — enumerate installed apps, sanitize, or `None`.
///
/// `adapter.executor.listInstalledApps()` races a `setTimeout(1000)`. Since the
/// Rust listing is synchronous it always finishes before the timer, so the
/// enumeration always wins (recorded divergence: the timeout arm is unreachable
/// for a synchronous listing); the budget is still scheduled through the seam.
/// A failed enumeration returns `None` so the description omits the list. On a
/// normal result the display names are filtered through
/// [`filter_apps_for_description`] against `home_dir`.
pub fn try_get_installed_app_names(
    host: &dyn ComputerUseMcpHost,
    home_dir: Option<&str>,
    timeout_ms: u64,
    sleep: &dyn Sleep,
    log: &(dyn Fn(&str) + Send + Sync),
) -> Option<Vec<String>> {
    let installed = match host.list_installed_apps() {
        Ok(apps) => apps,
        Err(err) => {
            log(&format!(
                "[Computer Use MCP] app enumeration failed: {}",
                error_message(&err)
            ));
            return None;
        }
    };

    // `mcpServer.ts:29-32` schedules the 1000ms timer and races it against the
    // enumeration. `listInstalledApps` is synchronous here, so the enumeration
    // always completes before the timer could fire and this never times out
    // (recorded divergence: the timer arm is unreachable for a synchronous
    // listing). The budget is still exercised through the injected clock, so a
    // test observes the `sleep(1000)` the timer would schedule.
    sleep.sleep_ms(timeout_ms as f64);

    let like: Vec<InstalledAppLike> = installed
        .iter()
        .map(|app| {
            InstalledAppLike::new(
                app.bundle_id.clone(),
                app.display_name.clone(),
                app.path.clone(),
            )
        })
        .collect();
    Some(filter_apps_for_description(&like, home_dir))
}

/// `mcpServer.ts:60-78` — the in-process server. Holds the adapter, the
/// coordinate mode, and the tool list the ListTools handler would return.
///
/// Legacy's `createComputerUseMcpServer` (the package factory) is not ported;
/// its observable CLI product is the replaced ListTools handler, so that is what
/// this struct exposes. `create` awaits the app enumeration exactly as
/// `mcpServer.ts:67` does, then builds the tools with the resulting names.
///
/// The coordinate mode is a constructor input ([`ComputerUseMcpServer::with_coordinate_mode`]):
/// `create` supplies the process-frozen value, so building a server in a test
/// with a literal never writes the global frozen slot.
pub struct ComputerUseMcpServer {
    caps: ToolCapabilities,
    coordinate_mode: CoordinateMode,
    installed_app_names: Option<Vec<String>>,
    is_disabled: bool,
}

impl ComputerUseMcpServer {
    /// `mcpServer.ts:60-78`.
    ///
    /// Production reads the frozen coordinate mode exactly once and delegates;
    /// tests build through [`Self::with_coordinate_mode`] with a literal so
    /// constructing a server never writes the process-global frozen slot.
    pub fn create(
        host: &dyn ComputerUseMcpHost,
        home_dir: Option<&str>,
        app_enum: AppEnumeration,
    ) -> Self {
        let coordinate_mode = get_chicago_coordinate_mode();
        Self::with_coordinate_mode(host, home_dir, app_enum, coordinate_mode)
    }

    /// The coordinate mode is injected by the caller: production reaches this
    /// through [`Self::create`] (one frozen read); tests pin a literal mode.
    pub fn with_coordinate_mode(
        host: &dyn ComputerUseMcpHost,
        _home_dir: Option<&str>,
        app_enum: AppEnumeration,
        coordinate_mode: CoordinateMode,
    ) -> Self {
        let installed_app_names = app_enum(&*host);
        let caps = host.capabilities();
        Self {
            caps: ToolCapabilities::new(caps.screenshot_filtering, caps.platform, false),
            coordinate_mode,
            installed_app_names,
            is_disabled: host.is_disabled(),
        }
    }

    /// `mcpServer.ts:68-72` — `buildComputerUseTools(capabilities,
    /// coordinateMode, installedAppNames)`.
    pub fn tools(&self) -> Vec<ToolDefinition> {
        build_computer_use_tools(
            &self.caps,
            self.coordinate_mode,
            self.installed_app_names.as_deref(),
        )
    }

    /// The replaced `ListTools` handler (`mcpServer.ts:73-75`): `{ tools: [] }`
    /// when the adapter is disabled, else the built tools as the MCP
    /// `{ name, description, inputSchema }` wire shape.
    pub fn list_tools(&self) -> Value {
        if self.is_disabled {
            return serde_json::json!({ "tools": [] });
        }
        serde_json::json!({ "tools": to_mcp_json(&self.tools()) })
    }
}

/// The app-enumeration step, injected so a test supplies a scripted list and a
/// recorder clock rather than a real adapter.
pub type AppEnumeration = Box<dyn Fn(&dyn ComputerUseMcpHost) -> Option<Vec<String>>>;

/// The production host adapter: the CLI singleton [`ComputerExecutor`] wrapped
/// exactly as `hostAdapter.ts:38-70` wraps `createCliExecutor`. `is_disabled` is
/// `!getChicagoEnabled()` (`hostAdapter.ts:56`), injected so the process-global
/// gate is not read at construction time.
pub struct CliComputerUseMcpHost {
    executor: Arc<crate::computer_use::executor::ComputerExecutor>,
    disabled: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl CliComputerUseMcpHost {
    pub fn new(
        executor: Arc<crate::computer_use::executor::ComputerExecutor>,
        disabled: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self { executor, disabled }
    }
}

impl ComputerUseMcpHost for CliComputerUseMcpHost {
    fn list_installed_apps(&self) -> Result<Vec<InstalledApp>, String> {
        self.executor.list_installed_apps()
    }
    fn capabilities(&self) -> CliCuCapabilities {
        self.executor.capabilities()
    }
    fn is_disabled(&self) -> bool {
        (self.disabled)()
    }
}

/// Build the production app-enumeration closure: reads the host, races the 1s
/// budget through the injected [`Sleep`], logs through [`crate::computer_use::log_debug`].
pub fn production_app_enumeration(
    home_dir: Option<String>,
    sleep: Arc<dyn Sleep>,
) -> AppEnumeration {
    Box::new(move |host: &dyn ComputerUseMcpHost| {
        try_get_installed_app_names(
            host,
            home_dir.as_deref(),
            APP_ENUM_TIMEOUT_MS,
            &*sleep,
            &|line| crate::computer_use::log_debug(line),
        )
    })
}

/// `client.ts:901-938` — the predicate `connect_startup_servers` consults to
/// decide whether a discovered entry is served in-process.
///
/// Legacy's guard is `(serverRef.type === 'stdio' || !serverRef.type) &&
/// isComputerUseMCPServer!(name)` (`client.ts:922-923`). A remote transport
/// carrying the same name is NOT intercepted — it reaches its own `http`/`sse`
/// branch — so the transport is part of the test, not only the name.
pub fn is_in_process_computer_use_entry(entry: &crate::mcp::McpServerEntry) -> bool {
    matches!(entry, crate::mcp::McpServerEntry::Stdio(_))
        && crate::computer_use::common::is_computer_use_mcp_server(entry.name())
}

/// The production binding for the in-process CU entry: the real [`ExecShell`],
/// the real wall clock, the real `home_dir`, and `is_disabled = !getChicagoEnabled()`.
///
/// [`ExecShell`]: crate::computer_use::seams::system::ExecShell
pub fn production_in_process_computer_use_client() -> Result<Box<dyn crate::mcp::McpClient>, String>
{
    let shell = Arc::new(crate::computer_use::seams::system::ExecShell);
    let sleep = Arc::new(crate::computer_use::seams::RealSleep);
    let home = crate::config::home_dir().map(|p| p.to_string_lossy().into_owned());
    build_in_process_computer_use_client(
        shell,
        sleep,
        home,
        Arc::new(|| !crate::computer_use::gates::get_chicago_enabled()),
    )
}

/// Compose the in-process [`McpClient`](crate::mcp::McpClient) for the
/// `computer-use` MCP entry — the seam `client.ts:921-938` reaches when its
/// stdio entry is named `computer-use`.
///
/// The real `shell` is injected and the real executor is built over it
/// (`mcpServer.ts:62` → `createCliExecutor`), `is_disabled` is the process-gate
/// probe `!getChicagoEnabled()` (`hostAdapter.ts:56`), and app enumeration reads
/// the real `home_dir` through `sleep`. Nothing here spawns or touches a
/// desktop: the executor's OS effects are all behind the [`Shell`] seam and are
/// only reached by a real `tools/call`.
pub fn build_in_process_computer_use_client(
    shell: Arc<dyn Shell>,
    sleep: Arc<dyn Sleep>,
    home_dir: Option<String>,
    is_disabled: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<Box<dyn crate::mcp::McpClient>, String> {
    let executor = Arc::new(crate::computer_use::create_cli_executor(
        platform_name(),
        shell,
    )?);
    let host = CliComputerUseMcpHost::new(Arc::clone(&executor), is_disabled);
    let app_enum = production_app_enumeration(home_dir, sleep);
    let server = ComputerUseMcpServer::create(&host, None, app_enum);
    Ok(server.in_process_client(executor))
}

/// `process.platform === 'win32' ? 'win32' : ...` — the three platform strings
/// `createCliExecutor` accepts (`executor.ts:301-303`). macOS maps to `darwin`,
/// everything else to `linux`, matching the axis the legacy gate chooses on.
fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        _ => "linux",
    }
}

/// `mcpServer.ts:85-106` — the stdio subprocess handoff.
///
/// Built eagerly (the app enumeration is awaited at `mcpServer.ts:89` before the
/// transport is created at `:90`). The stdio connect loop, the
/// `process.stdin` end/error → exit handlers, and the analytics flush
/// (`shutdown1PEventLogging`/`shutdownDatadog`) live in the `cli.tsx`/`main.rs`
/// subprocess entry points, which are orchestrator-contended, so this returns
/// the server for them to `connect`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ComputerUseMcpSubprocessHandoff {
    pub server: ComputerUseMcpServer,
    /// `createComputerUseMcpServerForCli` is the first debug line the subprocess
    /// entry logs (`mcpServer.ts:103` logs only *after* connect); carried for
    /// parity, not required by the connect.
    pub startup_log: &'static str,
}

impl ComputerUseMcpSubprocessHandoff {
    /// `runComputerUseMcpServer` up to `server.connect(transport)`
    /// (`mcpServer.ts:86-90`).
    ///
    /// The production entry: it reads the process-frozen mode and delegates.
    /// Tests build through [`Self::with_coordinate_mode`] instead.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn create(
        host: &dyn ComputerUseMcpHost,
        home_dir: Option<&str>,
        app_enum: AppEnumeration,
    ) -> Self {
        let coordinate_mode = get_chicago_coordinate_mode();
        Self::with_coordinate_mode(host, home_dir, app_enum, coordinate_mode)
    }

    /// Same delegation as [`ComputerUseMcpServer::with_coordinate_mode`]: the
    /// handoff takes the mode instead of reading the frozen slot itself.
    pub fn with_coordinate_mode(
        host: &dyn ComputerUseMcpHost,
        home_dir: Option<&str>,
        app_enum: AppEnumeration,
        coordinate_mode: CoordinateMode,
    ) -> Self {
        ComputerUseMcpSubprocessHandoff {
            server: ComputerUseMcpServer::with_coordinate_mode(
                host,
                home_dir,
                app_enum,
                coordinate_mode,
            ),
            startup_log: "[Computer Use MCP] Starting MCP server",
        }
    }
}

/// The in-process MCP client that stands in for `createLinkedTransportPair` +
/// `server.connect` (`client.ts:927-937`). This is what `McpRegistry::register`
/// consumes: [`list_tools`](McpClient::list_tools) answers the server's
/// `tools/list`, and the default [`list_tool_definitions`](McpClient::list_tool_definitions)
/// renames each through [`legacy_tool_name`], so the model sees
/// `mcp__computer-use__*`.
///
/// `call_tool` now runs the real dispatcher. Legacy's CLI host reaches
/// `handleToolCall` through `wrapper.tsx`'s `.call()` override; the Rust port
/// binds the same gate with [`bind_session_context`] and hands the post-gate
/// call to [`dispatch_tool_call`](crate::computer_use::dispatch::dispatch_tool_call).
/// [`SessionContext::production`] wires the ratatui permission handler
/// ([`crate::computer_use::wrapper::tty_permission_handler`]), so `request_access`
/// grants merge into the session allowlist and the next `screenshot`/`zoom`/
/// clipboard call enforces the granted ids instead of failing `allowlist_empty`.
/// The `--computer-use-mcp` subprocess keeps legacy's not-wired stub
/// (`mcpServer.ts:294-310`) — it has no session context.
struct ComputerUseInProcessClient {
    tools: Value,
    executor: Arc<ComputerExecutor>,
    dispatcher: WrapperDispatcher,
}

impl ComputerUseInProcessClient {
    fn invoke(&self, name: &str, arguments: &Value) -> crate::computer_use::wrapper::CuCallResult {
        let executor = Arc::clone(&self.executor);
        self.dispatcher
            .call_tool(name, arguments, &|n, a, overrides| {
                dispatch_tool_call(&executor, overrides, n, a)
            })
    }
}

/// `wrapper.tsx:268-278` — the CU content blocks as the MCP wire shape
/// (`{type:"text",text}` / `{type:"image",data,mimeType}`).
fn cu_content_value(content: &[CuContentBlock]) -> Value {
    Value::Array(
        content
            .iter()
            .map(|block| match block {
                CuContentBlock::Text { text } => {
                    serde_json::json!({ "type": "text", "text": text })
                }
                CuContentBlock::Image { mime_type, data } => {
                    serde_json::json!({ "type": "image", "data": data, "mimeType": mime_type })
                }
            })
            .collect(),
    )
}

impl crate::mcp::McpClient for ComputerUseInProcessClient {
    fn list_tools(&mut self) -> Result<Vec<Value>, anyhow::Error> {
        Ok(self
            .tools
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, anyhow::Error> {
        let result = self.invoke(name, &arguments);
        Ok(cu_content_value(&result.content))
    }

    fn call_tool_normalized(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: Value,
    ) -> Result<crate::mcp::McpToolResult, anyhow::Error> {
        let result = self.invoke(name, &arguments);
        Ok(crate::mcp::McpToolResult {
            server: self.server_name().to_owned(),
            name: name.to_owned(),
            call_id: call_id.to_owned(),
            content: cu_content_value(&result.content),
            is_error: result.is_error,
            meta: None,
            structured_content: None,
        })
    }

    fn server_name(&self) -> &str {
        crate::computer_use::COMPUTER_USE_MCP_SERVER_NAME
    }
}

impl ComputerUseMcpServer {
    /// Build the in-process [`McpClient`](crate::mcp::McpClient) binding for
    /// `client.ts:927-937`, ready for `McpRegistry::register`. The executor is
    /// the one the caller built (`mcpServer.ts:62`), so a tool call runs
    /// against the same backend the ListTools surface describes.
    pub fn in_process_client(
        &self,
        executor: Arc<ComputerExecutor>,
    ) -> Box<dyn crate::mcp::McpClient> {
        let ctx = Arc::new(SessionContext::production(
            &crate::computer_use::wrapper::process_esc_hotkey(),
            cfg!(target_os = "macos"),
        ));
        Box::new(ComputerUseInProcessClient {
            tools: self.list_tools(),
            executor,
            dispatcher: bind_session_context(ctx),
        })
    }
}
















































































































































































































































































































































 
