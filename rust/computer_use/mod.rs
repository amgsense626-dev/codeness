//! Computer-use subsystem — port of `src/utils/computerUse/`.
//!
//! ## What this is
//!
//! Legacy ships an in-process MCP server (`@ant/computer-use-mcp`) that lets the
//! model drive a desktop, and this directory is the CLI's *host* half of that
//! pair: the feature gates, a cross-session file lock, a run-loop pump, the
//! `ComputerExecutor` that wraps two native modules, the turn-end cleanup, the
//! MCP config/tool-name setup, and a Windows back-end built out of
//! PowerShell-generated Win32 scripts.
//!
//! ## The one constraint that shapes this module
//!
//! **Nothing here may touch a real desktop from a build, test, or verification
//! run.** The legacy back-ends inject keyboard and mouse events, capture the
//! screen, launch applications, and drive Word/Excel through COM. So every OS
//! interaction is behind a seam — [`seams::InputSink`], [`seams::NativeHost`],
//! [`seams::Clipboard`], [`seams::Shell`], [`seams::PowerShellRunner`] — and the
//! tests in every file assert *which* calls would be made with *which*
//! arguments, against a recorder. The real implementations are compiled but are
//! never invoked by a test; see [`seams`] for the reachability note.
//!
//! ## Module map (legacy -> Rust)
//!
//! | legacy | rust | notes |
//! |---|---|---|
//! | `common.ts` | [`common`] | constants, terminal bundle id |
//! | `appNames.ts` | [`app_names`] | noise filter + injection hardening |
//! | `gates.ts` | [`gates`] | GrowthBook switchboard, frozen coord mode |
//! | `computerUseLock.ts` | [`lock`] | O_EXCL cross-session mutex |
//! | `drainRunLoop.ts` | [`drain`] | refcounted CFRunLoop pump + 30s backstop |
//! | `inputLoader.ts` | [`input_loader`] | native input-module gate |
//! | `escHotkey.ts` | [`esc_hotkey`] | global Escape -> abort |
//! | `executor.ts` | [`executor`] | the `ComputerExecutor` orchestration |
//! | `hostAdapter.ts` | — | process singleton + TCC probe not ported |
//! | `cleanup.ts` | [`cleanup`] | turn-end unhide + release + notification |
//! | `setup.ts` | [`setup`] | dynamic MCP config + allowed tool names |
//! | `mcpServer.ts` | [`mcp_server`] | ListTools surface, 1s app-enum budget |
//! | `toolRendering.tsx` | — | React rendering overrides; §8 residue (no `tool_rendering` module exists) |
//! | `wrapper.tsx` | [`wrapper`] | session context, lock gate, result mapping |
//! | `platforms/*` | [`platforms`] | cross-platform back-end contract |
//! | `win32/*` | [`win32`] | PowerShell/Win32 script builders |
//! | `packages/@ant/computer-use-mcp/src/imageResize.ts` | [`image_resize`] | API transcoder pre-size |
//! | `packages/@ant/computer-use-mcp/src/toolCalls.ts` | [`dispatch`] | the 24-tool `dispatchAction` table |
//!
//! ## Not ported, and why
//!
//! `toolRendering.tsx`'s React element construction and `wrapper.tsx`'s
//! `ComputerUseApproval` dialog become plain text/struct shapes here: the TUI is
//! being rebuilt with ratatui rather than translated component-by-component (a
//! locked contract in the runbook), so the *strings* and the *decision data* are
//! ported and the Ink tree is not. The package's permission handlers
//! (`request_access` / `request_teach_access`), teach mode, display pinning and
//! the frontmost/hit-test/pixel-compare gates remain named edges — see
//! [`wrapper`] for the gate and [`dispatch`] for which overrides are consumed.

pub mod app_names;
pub mod cleanup;
pub mod common;
pub mod dispatch;
pub mod drain;
pub mod esc_hotkey;
pub mod executor;
pub mod gates;
// Test-only checked-in baselines for `tests/*_oracle.ts`; see the file header.
// `pub(crate)` rather than private because its `#[cfg(test)]` consumers include
// `crate::tools::synthetic_output`, which is not a descendant of this module.
#[cfg(test)]
pub(crate) mod golden;

                      
pub mod image_resize;
pub mod input_loader;
pub mod lock;
pub mod mcp_server;
pub mod platforms;
pub mod seams;
pub mod setup;
pub(crate) mod tool_definitions;
pub mod win32;
pub mod wrapper;

pub use common::COMPUTER_USE_MCP_SERVER_NAME;
pub use executor::create_cli_executor;
pub use setup::setup_computer_use_mcp;
// The two callers r98 left unported. `mcp_server` is legacy's `mcpServer.ts`
// (the in-process MCP server whose ListTools handler is where `app_names` is
// reached); `cleanup` is legacy's `cleanup.ts` (the turn-end unhide + lock
// release, where `lock` is reached). Re-exported so the crate root reaches them
// and, transitively, `lock` and `app_names`.

// ---------------------------------------------------------------------------
// Small process-level helpers the seams need
// ---------------------------------------------------------------------------

/// `Date.now()`. Every subsystem that needs wall time takes it through a trait
/// so a test can pin it; this free function is only the production accessor.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `logForDebugging` (`src/utils/debug.ts`). Debug channel only, never
/// user-facing output — same routing rule every other lane states for this
/// function. Emitted to stderr so a `-q` run does not gain stdout noise.
pub fn log_debug(message: &str) {
    if debug_logging_enabled() {
        eprintln!("[debug] {message}");
    }
}

/// Legacy's debug logger is gated on the log level; the equivalent here is the
/// same env trio the other lanes use.
fn debug_logging_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        ["CODENESS_DEBUG", "CLAUDE_CODE_DEBUG", "DEBUG"]
            .iter()
            .any(|key| {
                std::env::var_os(key)
                    .map(|v| !v.to_string_lossy().trim().is_empty())
                    .unwrap_or(false)
            })
    })
}

/// `getSessionId()` (`src/bootstrap/state.ts`).
///
/// The session id lives in the transport/session lanes' state, not here, and
/// neither exposes a global getter — so this is the documented injection point:
/// `main.rs` calls [`set_session_id`] at startup, and the fallback (a stable
/// per-process id derived from the PID) exists only so nothing panics if the
/// wiring is missing.
pub fn session_id() -> String {
    SESSION_ID
        .get_or_init(|| format!("pid-{}", std::process::id()))
        .clone()
}

static SESSION_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Install the real session id. Wiring point for `main.rs`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_session_id(id: impl Into<String>) -> bool {
    SESSION_ID.set(id.into()).is_ok()
}

/// `errorMessage(err)` (`src/utils/errors.ts`) — the message of a thrown value.
pub fn error_message(err: &str) -> String {
    err.to_owned()
}

/// Build the turn-end [`cleanup::CleanupContext`] for the main.rs
/// `ask_with_cancel` turn-end call (legacy `stopHooks.ts:166-169`).
///
/// Uses the process-global lock handle and esc hotkey — the same instances
/// the wrapper acquire registers on (`wrapper::process_esc_hotkey`,
/// `lock::process_lock_handle`) — the process-global app-state slice shared
/// with the wrapper producer (`wrapper::SessionContext::production`'s
/// static), and a no-sink OS notification, matching legacy's `?.` when no
/// notification host is installed. On Windows `is_darwin` is false, so the
/// unhide and esc unregister are both no-ops and the lock pre-check returns
/// before any disk I/O on a non-CU turn.
/// The hidden set itself is produced by the wrapper producer
/// (`wrapper::SessionContext::on_apps_hidden`, `wrapper.tsx:101-115`) and
/// read back from the shared slice by the caller; this constructor only
/// assembles the process-global handles around it.
pub fn turn_cleanup_context(
    hidden_during_turn: Option<Vec<String>>,
    clear_hidden_during_turn: Box<dyn FnMut() + Send>,
) -> cleanup::CleanupContext {
    let esc = crate::computer_use::wrapper::process_esc_hotkey();
    let lock = crate::computer_use::lock::process_lock_handle();
    cleanup::CleanupContext {
        hidden_during_turn,
        clear_hidden_during_turn,
        lock,
        esc,
        is_darwin: false,
        host: std::sync::Arc::new(crate::computer_use::seams::host::UnsupportedHost::new()),
        sleep: std::sync::Arc::new(crate::computer_use::seams::RealSleep),
        unhide_timeout_ms: cleanup::UNHIDE_TIMEOUT_MS,
        send_os_notification: Box::new(|_n| {}),
        log: Box::new(|line| crate::computer_use::log_debug(line)),
    }
}

































 
