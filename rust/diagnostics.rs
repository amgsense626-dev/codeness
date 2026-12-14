//! Port of `src/utils/diagLogs.ts` plus the uncaught-exception handler in
//! `src/utils/gracefulShutdown.ts:301-309`.
//!
//! One JSON object per line, appended to `CLAUDE_CODE_DIAGNOSTICS_FILE`.
//! `data` is scrubbed for credentials, user paths and terminal controls at the
//! append boundary; callers should still avoid prompts and project content.
//! The panic message is logged because Node's `uncaughtException` handler logs
//! `error.message` too, truncated to 2000 UTF-16 code units there and 2000
//! `char`s here.
//!
//! The file also carries the debug logger from `src/utils/debug.ts` and its
//! category filter from `src/utils/debugFilter.ts`: [`DebugLogLevel`],
//! [`DebugFilter`], [`DebugLogConfig`] and [`DebugLogWriter`] are the
//! level/filter/destination/flush stack behind `logForDebugging`, and
//! [`arm_debug_logging`] / [`log_for_debugging`] / [`flush_debug_logs`] are
//! the process-level seam `main.rs` wires its `--debug` path through.

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;
use serde_json::{Value, json};
use time::OffsetDateTime;

pub const DIAGNOSTICS_FILE_ENV: &str = "CLAUDE_CODE_DIAGNOSTICS_FILE";
const MAX_ERROR_MESSAGE_CHARS: usize = 2000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_ERROR_STACK_CHARS: usize = 4000;

/// Whether the interactive TUI currently owns the terminal modes this process
/// enabled (raw mode, mouse capture, bracketed paste).
///
/// Set by the TUI loop when it arms `MouseCaptureGuard` and by the fallback
/// REPL before it prints its prompt. The panic hook reads it to decide whether
/// to emit the restore byte sequence: a panic in a non-TTY `-p`/piped run must
/// write NOTHING to stdout (legacy's `cleanupTerminalModes` no-ops when
/// `!process.stdout.isTTY`), while a panic inside the TUI must release mouse
/// capture and bracketed paste so the user's shell is not left swallowing
/// clicks. `gracefulShutdown.ts:59-140`.
static TERMINAL_ARMED: AtomicBool = AtomicBool::new(false);

/// The thread that armed the restore (the TUI owner). A panic hook fires
/// before `catch_unwind` can intercept anything, so a *caught* worker panic
/// (tool workers, subagents — deliberately non-fatal) would otherwise run
/// the full terminal restore mid-session: raw mode off, mouse/paste modes
/// disabled, and a "restart codeness" line on stderr, while the TUI keeps
/// running on a now-broken terminal. Restoring only on the owner thread
/// keeps worker panics to their own unwind/guard cleanup. Set and cleared
/// only by arm/disarm under this mutex; the lock is held for one store and
/// never across user code, and poison is recovered like the other process
/// statics in this module.
static TERMINAL_OWNER: std::sync::Mutex<Option<std::thread::ThreadId>> =
    std::sync::Mutex::new(None);

fn terminal_owner_is_current() -> bool {
    let current = std::thread::current().id();
    TERMINAL_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .map_or(false, |owner| owner == current)
}

/// Arm the panic-hook terminal restore. Called by the TUI after it enables
/// bracketed paste and (optionally) mouse capture, in the same position where
/// `MouseCaptureGuard` is armed — so a panic anywhere in the loop unwinds with
/// the flag set and the hook can still restore. Idempotent; the loop disarms
/// on orderly exit (see [`disarm_terminal_restore`]).
pub fn arm_terminal_restore() {
    *TERMINAL_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(std::thread::current().id());
    TERMINAL_ARMED.store(true, Ordering::SeqCst);
}

/// Disarm the panic-hook terminal restore on orderly exit, after the normal
/// teardown has already written its own disables. Without this, a later panic
/// outside the TUI (e.g. during shutdown cleanup) would write a stale restore
/// sequence to a terminal the process no longer owns.
pub fn disarm_terminal_restore() {
    TERMINAL_ARMED.store(false, Ordering::SeqCst);
    *TERMINAL_OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
}






 

/// The restore byte sequence written to stdout by the panic hook when the TUI
/// is armed.
///
/// Order mirrors legacy `cleanupTerminalModes` (`gracefulShutdown.ts:64-115`):
/// disable mouse tracking FIRST (so the terminal stops sending events while
/// the rest of the teardown runs), then disable extended key reporting, focus
/// events, bracketed paste, and show the cursor. Each sequence is a no-op on a
/// terminal that does not support it, and the sequence set is exactly the
/// DEC private-mode resets this process can enable:
/// - mouse: `ESC[?1006l ESC[?1015l ESC[?1003l ESC[?1002l ESC[?1000l` (crossterm
///   `DisableMouseCapture`, the exact inverse of `EnableMouseCapture`; legacy
///   DISABLE_MOUSE_TRACKING at `src/ink/termio/dec.ts:56` omits RXVT mode 1015)
/// - bracketed paste: `ESC[?2004l` (crossterm `DisableBracketedPaste`; legacy
///   DBP, `dec.ts:40`)
/// - SGR reset, autowrap restore, cursor, alt-screen exit: `ESC[0m ESC[?7h
///   ESC[?25h ESC[?1049l` — the suffix is exactly the session viewport's
///   LEAVE leg (`tty/session_viewport.rs`), so an owner-thread panic whose
///   guards never got to Drop (double panic, abort) still leaves the
///   alternate screen instead of stranding the user's shell inside it.
///   Emitting exits for modes never entered is a no-op on real terminals.
///
/// The extended-key/focus sequences legacy also sends (`DISABLE_MODIFY_OTHER_KEYS`
/// `ESC[>4m`, `DISABLE_KITTY_KEYBOARD` `ESC[<u`, `DFE` `ESC[?1004l`) are
/// deliberately not emitted: this process never enables them (no `EnableFocusChange`
/// or kitty-keyboard enable exists anywhere in `rust/`), so emitting their
/// disables would be dead resets with no mode to release.
pub fn terminal_restore_sequence() -> &'static [u8] {
    b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?2004l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l"
}

/// Write the restore sequence to stdout if — and only if — the TUI armed it
/// and stdout is a terminal (legacy's `if (!process.stdout.isTTY) return` at
/// `gracefulShutdown.ts:60`). Errors are ignored: the process is already on
/// the way out and a dead terminal (SIGHUP after close) must not panic inside
/// the panic hook.
fn restore_terminal_on_panic() {
    // Owner-thread only: caught worker/subagent panics must not tear down
    // the live TUI's terminal modes (see TERMINAL_OWNER). The diagnostics
    // log in the hook still records those panics.
    if !TERMINAL_ARMED.load(Ordering::SeqCst)
        || !terminal_owner_is_current()
        || !std::io::stdout().is_terminal()
    {
        return;
    }
    let _ = crossterm::terminal::disable_raw_mode();
    let mut out = std::io::stdout();
    let _ = out.write_all(terminal_restore_sequence());
    let _ = out.flush();
    let _ = writeln!(
        std::io::stderr(),
        "codeness: Unexpected TUI error. Restart codeness and use /resume to reopen a saved conversation. Unsaved input may be lost."
    );
}

pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Restore the terminal FIRST, before the diagnostics write and the
        // previous hook. If the diagnostics file path is on a slow device, the
        // user watches a frozen, mouse-swallowing terminal until it lands —
        // legacy does the same ordering (`cleanupTerminalModes` runs before
        // analytics flush in `gracefulShutdown`, `:419`).
        restore_terminal_on_panic();
        let message = match info.payload().downcast_ref::<&str>() {
            Some(text) => (*text).to_owned(),
            None => match info.payload().downcast_ref::<String>() {
                Some(text) => text.clone(),
                None => "non-string panic payload".to_owned(),
            },
        };
        log_for_diagnostics_no_pii(
            "error",
            "uncaught_exception",
            json!({
                "error_name": "panic",
                "error_message": truncate_chars(&message, MAX_ERROR_MESSAGE_CHARS),
            }),
        );
        previous(info);
    }));
}

/// `unhandledRejection` handler (`gracefulShutdown.ts:313-334`): builds the
/// diagnostics payload for an unhandled promise rejection and drains it to
/// the diagnostics file.
///
/// For an `Error`-shaped reason the payload carries `error_name`,
/// `error_message` (2000-code-unit cap) and `error_stack` (4000-code-unit
/// cap, present only when a stack is available — `reason.stack?.slice(...)`
/// drops the key entirely when `stack` is `undefined`). For any other
/// reason the payload is just `error_message` holding `String(reason)`
/// under the same 2000 cap, with no `error_name`/`error_stack` keys.
///
/// Truncation counts `char`s here (the same documented divergence the
/// module header already takes for `error_message`); the caps are the
/// legacy 2000/4000.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unhandled_rejection_data(reason: &Value) -> Value {
    match reason {
        Value::Object(map) => {
            let name = map.get("name").and_then(Value::as_str).unwrap_or("Error");
            let message = map
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut data = json!({
                "error_name": name,
                "error_message": truncate_chars(message, MAX_ERROR_MESSAGE_CHARS),
            });
            if let Some(stack) = map.get("stack").and_then(Value::as_str) {
                data["error_stack"] = json!(truncate_chars(stack, MAX_ERROR_STACK_CHARS));
            }
            data
        }
        Value::String(text) => json!({
            "error_message": truncate_chars(text, MAX_ERROR_MESSAGE_CHARS),
        }),
        _ => json!({
            "error_message": truncate_chars(&reason.to_string(), MAX_ERROR_MESSAGE_CHARS),
        }),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn log_unhandled_rejection(reason: &Value) {
    log_for_diagnostics_no_pii(
        "error",
        "unhandled_rejection",
        unhandled_rejection_data(reason),
    );
}

pub fn log_for_diagnostics_no_pii(level: &str, event: &str, data: Value) {
    let Some(path) = diagnostics_path_from(std::env::var_os(DIAGNOSTICS_FILE_ENV)) else {
        return;
    };
    let entry = json!({
        "timestamp": utc_now_rfc3339(),
        "level": level,
        "event": event,
        "data": crate::error_log::redact_json_for_log(&data),
    });
    let Ok(line) = serde_json::to_string(&entry) else {
        return;
    };
    let _ = append_line(&path, &format!("{line}\n"));
}

fn diagnostics_path_from(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    let append = || {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        file.write_all(line.as_bytes())
    };
    if append().is_ok() {
        return Ok(());
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    append()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn utc_now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

pub const DEBUG_LOG_LEVEL_ENV: &str = "CLAUDE_CODE_DEBUG_LOG_LEVEL";
pub const DEBUG_LOGS_DIR_ENV: &str = "CLAUDE_CODE_DEBUG_LOGS_DIR";
const DEBUG_ENV: &str = "DEBUG";
const DEBUG_SDK_ENV: &str = "DEBUG_SDK";
const USER_TYPE_ENV: &str = "USER_TYPE";
const NODE_ENV_ENV: &str = "NODE_ENV";
const CLAUDE_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";

static RUNTIME_DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);
static HAS_FORMATTED_OUTPUT: AtomicBool = AtomicBool::new(false);

/// `getHasFormattedOutput`/`setHasFormattedOutput` (`debug.ts:127-133`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_has_formatted_output(value: bool) {
    HAS_FORMATTED_OUTPUT.store(value, Ordering::SeqCst);
    // Legacy reads the global per `logForDebugging` call (`debug.ts:217`);
    // keep the armed process config (and any live writer snapshot) in sync so
    // a format switch after arming still JSON-encodes multiline messages.
    if let Some(state) = process_debug_log().as_mut() {
        state.config.has_formatted_output = value;
        if let Some(writer) = state.writer.as_mut() {
            writer.config.has_formatted_output = value;
        }
    }
}

pub fn has_formatted_output() -> bool {
    HAS_FORMATTED_OUTPUT.load(Ordering::SeqCst)
}

/// The module-level `runtimeDebugEnabled` (`debug.ts:42`), set by
/// [`DebugLogConfig::enable_debug_logging`].
pub fn runtime_debug_enabled() -> bool {
    RUNTIME_DEBUG_ENABLED.load(Ordering::SeqCst)
}

/// `DebugLogLevel` (`debug.ts:18-26`) in the legacy order. The derived
/// `Ord` is `LEVEL_ORDER`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum DebugLogLevel {
    Verbose,
    #[default]
    Debug,
    Info,
    Warn,
    Error,
}

impl DebugLogLevel {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verbose => "verbose",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// `level.toUpperCase()` in `logForDebugging` (`debug.ts:221`).
    pub fn upper(self) -> &'static str {
        match self {
            Self::Verbose => "VERBOSE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "verbose" => Some(Self::Verbose),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// `getMinDebugLogLevel` (`debug.ts:34-40`): lowercase, trim, and fall back to
/// `debug` for anything outside `LEVEL_ORDER`.
pub fn min_debug_log_level(raw: Option<&str>) -> DebugLogLevel {
    raw.map(|raw| raw.trim().to_lowercase())
        .and_then(|raw| DebugLogLevel::from_name(&raw))
        .unwrap_or(DebugLogLevel::Debug)
}

/// `DebugFilter` (`debugFilter.ts:3-7`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugFilter {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub is_exclusive: bool,
}

/// `parseDebugFilter` (`debugFilter.ts:17-56`). Mixed inclusive/exclusive
/// filters, blank strings and comma-only strings all parse to `None` (show
/// everything).
pub fn parse_debug_filter(filter: Option<&str>) -> Option<DebugFilter> {
    let filter = filter?;
    if filter.trim().is_empty() {
        return None;
    }
    let filters: Vec<&str> = filter
        .split(',')
        .map(str::trim)
        .filter(|filter| !filter.is_empty())
        .collect();
    if filters.is_empty() {
        return None;
    }
    let has_exclusive = filters.iter().any(|filter| filter.starts_with('!'));
    let has_inclusive = filters.iter().any(|filter| !filter.starts_with('!'));
    if has_exclusive && has_inclusive {
        return None;
    }
    // `replace(/^!/, '')` removes at most one leading `!`.
    let clean: Vec<String> = filters
        .iter()
        .map(|filter| filter.strip_prefix('!').unwrap_or(filter).to_lowercase())
        .collect();
    Some(DebugFilter {
        include: if has_exclusive {
            Vec::new()
        } else {
            clean.clone()
        },
        exclude: if has_exclusive { clean } else { Vec::new() },
        is_exclusive: has_exclusive,
    })
}

static MCP_CATEGORY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^MCP server ["']([^"']+)["']"#).expect("valid regex"));
static PREFIX_CATEGORY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([^:\[]+):").expect("valid regex"));
static BRACKET_CATEGORY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([^\]]+)]").expect("valid regex"));
static SECONDARY_CATEGORY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r":\s*([^:]+?)(?:\s+(?:type|mode|status|event))?:").expect("valid regex")
});

/// `extractDebugCategories` (`debugFilter.ts:66-112`): the MCP, prefix,
/// bracket, `1p event:` and secondary patterns, lowercased and de-duplicated
/// in first-seen order.
pub fn extract_debug_categories(message: &str) -> Vec<String> {
    let mut categories = Vec::new();
    if let Some(captures) = MCP_CATEGORY_RE.captures(message) {
        categories.push("mcp".to_owned());
        if let Some(name) = captures.get(1) {
            categories.push(name.as_str().to_lowercase());
        }
    } else if let Some(captures) = PREFIX_CATEGORY_RE.captures(message) {
        if let Some(prefix) = captures.get(1) {
            categories.push(prefix.as_str().trim().to_lowercase());
        }
    }
    if let Some(captures) = BRACKET_CATEGORY_RE.captures(message) {
        if let Some(tag) = captures.get(1) {
            categories.push(tag.as_str().trim().to_lowercase());
        }
    }
    if message.to_lowercase().contains("1p event:") {
        categories.push("1p".to_owned());
    }
    if let Some(captures) = SECONDARY_CATEGORY_RE.captures(message) {
        if let Some(secondary) = captures.get(1) {
            let secondary = secondary.as_str().trim().to_lowercase();
            // JS `.length` counts UTF-16 code units.
            if secondary.encode_utf16().count() < 30 && !secondary.contains(' ') {
                categories.push(secondary);
            }
        }
    }
    let mut unique = Vec::with_capacity(categories.len());
    for category in categories {
        if !unique.contains(&category) {
            unique.push(category);
        }
    }
    unique
}

/// `shouldShowDebugCategories` (`debugFilter.ts:120-146`). Uncategorized
/// messages are hidden whenever a filter is active, in both modes.
pub fn should_show_debug_categories(categories: &[String], filter: Option<&DebugFilter>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if categories.is_empty() {
        return false;
    }
    if filter.is_exclusive {
        !categories
            .iter()
            .any(|category| filter.exclude.contains(category))
    } else {
        categories
            .iter()
            .any(|category| filter.include.contains(category))
    }
}

/// `shouldShowDebugMessage` (`debugFilter.ts:153-166`).
pub fn should_show_debug_message(message: &str, filter: Option<&DebugFilter>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    should_show_debug_categories(&extract_debug_categories(message), Some(filter))
}

/// The process inputs `debug.ts` reads globally. Tests build it directly;
/// [`DebugLogConfig::from_process`] reads the real argv and environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DebugLogConfig {
    pub args: Vec<String>,
    pub debug_env: Option<String>,
    pub debug_sdk_env: Option<String>,
    pub user_type: Option<String>,
    pub node_env: Option<String>,
    pub debug_log_level: Option<String>,
    pub debug_logs_dir: Option<String>,
    pub config_dir: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub session_id: String,
    pub has_formatted_output: bool,
    pub runtime_debug_enabled: bool,
}

impl DebugLogConfig {
    pub fn from_process(session_id: &str) -> Self {
        let env = |name: &str| std::env::var(name).ok();
        Self {
            args: std::env::args().skip(1).collect(),
            debug_env: env(DEBUG_ENV),
            debug_sdk_env: env(DEBUG_SDK_ENV),
            user_type: env(USER_TYPE_ENV),
            node_env: env(NODE_ENV_ENV),
            debug_log_level: env(DEBUG_LOG_LEVEL_ENV),
            debug_logs_dir: env(DEBUG_LOGS_DIR_ENV),
            config_dir: env(CLAUDE_CONFIG_DIR_ENV),
            home_dir: crate::config::home_dir(),
            session_id: session_id.to_owned(),
            has_formatted_output: has_formatted_output(),
            runtime_debug_enabled: runtime_debug_enabled(),
        }
    }

    /// `isDebugToStdErr` (`debug.ts:85-89`).
    pub fn debug_to_stderr(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--debug-to-stderr" || arg == "-d2e")
    }

    /// `getDebugFilePath` (`debug.ts:91-102`), both spellings.
    pub fn debug_file_path(&self) -> Option<String> {
        for (index, arg) in self.args.iter().enumerate() {
            if let Some(path) = arg.strip_prefix("--debug-file=") {
                return Some(path.to_owned());
            }
            if arg == "--debug-file" {
                if let Some(path) = self.args.get(index + 1) {
                    return Some(path.clone());
                }
            }
        }
        None
    }

    /// `getDebugFilter` (`debug.ts:73-83`): only the `--debug=<pattern>`
    /// spelling carries a filter.
    pub fn debug_filter(&self) -> Option<DebugFilter> {
        let pattern = self
            .args
            .iter()
            .find_map(|arg| arg.strip_prefix("--debug="))?;
        parse_debug_filter(Some(pattern))
    }

    /// `isDebugMode` (`debug.ts:44-57`).
    pub fn debug_mode(&self) -> bool {
        let truthy = |value: Option<&str>| value.is_some_and(crate::config::is_env_truthy);
        self.runtime_debug_enabled
            || truthy(self.debug_env.as_deref())
            || truthy(self.debug_sdk_env.as_deref())
            || self.args.iter().any(|arg| arg == "--debug" || arg == "-d")
            || self.debug_to_stderr()
            || self.args.iter().any(|arg| arg.starts_with("--debug="))
            || self.debug_file_path().is_some()
    }

    /// `getMinDebugLogLevel` (`debug.ts:34-40`).
    pub fn min_level(&self) -> DebugLogLevel {
        min_debug_log_level(self.debug_log_level.as_deref())
    }

    /// `getDebugLogPath` (`debug.ts:230-236`).
    pub fn log_path(&self) -> Option<PathBuf> {
        debug_log_path(
            self.debug_file_path().as_deref(),
            self.debug_logs_dir.as_deref(),
            self.config_dir.as_deref(),
            self.home_dir.as_deref(),
            &self.session_id,
        )
    }

    /// `shouldLogDebugMessage` (`debug.ts:104-125`): the level gate, the
    /// test-environment gate, the debug-mode gate and the category filter.
    pub fn should_log(&self, message: &str, level: DebugLogLevel) -> bool {
        if level < self.min_level() {
            return false;
        }
        if self.node_env.as_deref() == Some("test") && !self.debug_to_stderr() {
            return false;
        }
        if self.user_type.as_deref() != Some("ant") && !self.debug_mode() {
            return false;
        }
        should_show_debug_message(message, self.debug_filter().as_ref())
    }

    /// The `output` line `logForDebugging` builds (`debug.ts:216-221`).
    /// Free-form text is scrubbed here so file and stderr destinations share
    /// the same credential, path and terminal-control boundary.
    pub fn format_line(&self, message: &str, level: DebugLogLevel, timestamp: &str) -> String {
        let message = crate::error_log::redact_for_log(message);
        let message = if self.has_formatted_output && message.contains('\n') {
            serde_json::to_string(&message).unwrap_or_else(|_| message.clone())
        } else {
            message
        };
        format!("{timestamp} [{}] {}\n", level.upper(), message.trim())
    }

    /// `enableDebugLogging` (`debug.ts:64-69`): returns whether logging was
    /// already active before the call.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn enable_debug_logging(&mut self) -> bool {
        let was_active = self.debug_mode() || self.user_type.as_deref() == Some("ant");
        RUNTIME_DEBUG_ENABLED.store(true, Ordering::SeqCst);
        self.runtime_debug_enabled = true;
        was_active
    }
}

/// `getDebugLogPath` (`debug.ts:230-236`): `--debug-file`, then
/// `CLAUDE_CODE_DEBUG_LOGS_DIR`, then
/// `getClaudeConfigHomeDir()/debug/<sessionId>.txt`.
///
/// The middle arm uses the environment value as the whole path even though its
/// name says "dir": legacy's `??` chain does not append a filename.
pub fn debug_log_path(
    debug_file: Option<&str>,
    debug_logs_dir: Option<&str>,
    config_dir: Option<&str>,
    home_dir: Option<&Path>,
    session_id: &str,
) -> Option<PathBuf> {
    if let Some(path) = debug_file {
        return Some(PathBuf::from(path));
    }
    if let Some(path) = debug_logs_dir {
        return Some(PathBuf::from(path));
    }
    let config_home = match config_dir {
        Some(dir) => crate::config::normalize_path_nfc(Path::new(dir)),
        None => crate::config::normalize_path_nfc(&home_dir?.join(".codeness")),
    };
    Some(config_home.join("debug").join(format!("{session_id}.txt")))
}

/// `logForDebugging`'s destination half (`debug.ts:155-201`): stderr when
/// `--debug-to-stderr` is set, otherwise a buffered append to the debug log
/// file. The writer is the `createBufferedWriter` port in
/// [`crate::error_log`], so `flush`/`dispose` drain the same batch.
/// `updateLatestDebugLogSymlink` (`debug.ts:238-253`): repoint `<dir>/latest`
/// at the current debug log. Legacy swallows every failure, and Windows
/// symlink creation normally needs a privilege the CLI does not hold, so the
/// refresh is best-effort here too.
fn update_latest_symlink(log_path: &std::path::Path) {
    let Some(dir) = log_path.parent() else {
        return;
    };
    let latest = dir.join("latest");
    if latest.symlink_metadata().is_ok() {
        let _ = std::fs::remove_file(&latest);
        let _ = std::fs::remove_dir(&latest);
    }
    let _ = std::os::windows::fs::symlink_file(log_path, &latest);
}

pub struct DebugLogWriter {
    config: DebugLogConfig,
    writer: Option<crate::error_log::BufferedWriter>,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    log_path: Option<PathBuf>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DebugLogWriter {
    /// `getDebugWriter` (`debug.ts:155-189`): `flushIntervalMs: 1000`,
    /// `maxBufferSize: 100` and `immediateMode: isDebugMode()`. A `--debug`
    /// run therefore writes every line synchronously (legacy's #22257 fix:
    /// async writes are lost on direct `process.exit()`), while ants without
    /// `--debug` coalesce into ~1/sec batches.
    pub fn new(config: DebugLogConfig) -> Self {
        let log_path = if config.debug_to_stderr() {
            None
        } else {
            config.log_path()
        };
        let writer = log_path.as_ref().map(|path| {
            let path = path.clone();
            crate::error_log::BufferedWriter::with_options(
                move |content| {
                    append_line(&path, content)?;
                    // Legacy refreshes `latest` after the append lands
                    // (`debug.ts:150` async leg, `:176` sync leg), not when a
                    // line is merely pushed into the buffer.
                    update_latest_symlink(&path);
                    Ok(())
                },
                crate::error_log::BufferedWriterOptions {
                    immediate_mode: config.debug_mode(),
                    ..Default::default()
                },
            )
        });
        Self {
            config,
            writer,
            log_path,
        }
    }

    /// Production constructor: the real argv and environment, like legacy's
    /// module-level `logForDebugging` reads them. `session_id` is the
    /// `getSessionId()` leg of the default log path (`debug.ts:234`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_process(session_id: &str) -> Self {
        Self::new(DebugLogConfig::from_process(session_id))
    }

    /// `logForDebugging` (`debug.ts:203-228`): gate, format, route.
    pub fn log_for_debugging(&self, message: &str, level: DebugLogLevel) -> std::io::Result<()> {
        if !self.config.should_log(message, level) {
            return Ok(());
        }
        let timestamp = OffsetDateTime::now_utc()
            .format(time::macros::format_description!(
                "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
            ))
            .map_err(std::io::Error::other)?;
        let line = self.config.format_line(message, level, &timestamp);
        if self.config.debug_to_stderr() {
            let mut stderr = std::io::stderr();
            stderr.write_all(line.as_bytes())?;
            stderr.flush()
        } else if let Some(writer) = &self.writer {
            writer.write(&line)
        } else {
            Ok(())
        }
    }

    /// `flushDebugLogs` (`debug.ts:198-201`).
    pub fn flush(&self) -> std::io::Result<()> {
        self.writer
            .as_ref()
            .map_or(Ok(()), crate::error_log::BufferedWriter::flush)
    }

    /// The caller-driven timer half of the buffered (ant) path
    /// (`bufferedWriter.ts:49-53`): flush once `flushIntervalMs` has elapsed
    /// since the first buffered chunk. Rust has no event loop to run the
    /// `setTimeout`, so the run loop ticks this.
    pub fn flush_if_due(&self) -> std::io::Result<()> {
        self.writer
            .as_ref()
            .map_or(Ok(()), crate::error_log::BufferedWriter::flush_if_due)
    }

    pub fn dispose(&self) -> std::io::Result<()> {
        self.writer
            .as_ref()
            .map_or(Ok(()), crate::error_log::BufferedWriter::dispose)
    }

    /// `enableDebugLogging` (`debug.ts:64-69`) on this writer's config.
    pub fn enable_debug_logging(&mut self) -> bool {
        self.config.enable_debug_logging()
    }

    pub fn config(&self) -> &DebugLogConfig {
        &self.config
    }

    /// The resolved file destination (`getDebugLogPath`, `debug.ts:230-236`);
    /// `None` when routing to stderr or when no path resolves.
    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }
}

/// The process-level debug-log seam behind `main.rs`'s `log_debug`: legacy's
/// module state (`debug.ts:135-136`, `debugWriter`/`pendingWrite`) with the
/// same lazy construction — the writer (and its `immediateMode`) is created
/// on the first message that passes the gates, exactly like `getDebugWriter`
/// (`debug.ts:155-156`). Arm once at startup; the gates inside
/// [`DebugLogConfig::should_log`] make arming safe even when debug logging is
/// off (ants log without `--debug`, everyone else is filtered).
struct ProcessDebugLog {
    config: DebugLogConfig,
    writer: Option<DebugLogWriter>,
}

static PROCESS_DEBUG_LOG: std::sync::Mutex<Option<ProcessDebugLog>> = std::sync::Mutex::new(None);

fn process_debug_log() -> std::sync::MutexGuard<'static, Option<ProcessDebugLog>> {
    PROCESS_DEBUG_LOG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Arm the process debug log with an explicit config (tests, or a caller that
/// already holds the parsed inputs). Replaces any previous arm.
pub fn arm_debug_logging(config: DebugLogConfig) {
    *process_debug_log() = Some(ProcessDebugLog {
        config,
        writer: None,
    });
}

/// Arm from the real argv/environment — the production call site
/// (`init_debug_logging` in `main.rs`). `session_id` fills the
/// `getSessionId()` leg of the default path (`debug.ts:234`).
pub fn arm_debug_logging_from_process(session_id: &str) {
    arm_debug_logging(DebugLogConfig::from_process(session_id));
}

/// The process-level `logForDebugging` (`debug.ts:203-228`). A no-op when
/// unarmed or gated; write errors are swallowed because debug logging must
/// never take the run down (legacy's async leg ends in `.catch(noop)`,
/// `debug.ts:184`).
pub fn log_for_debugging(message: &str, level: DebugLogLevel) {
    let mut guard = process_debug_log();
    let Some(state) = guard.as_mut() else {
        return;
    };
    if !state.config.should_log(message, level) {
        return;
    }
    if state.writer.is_none() {
        state.writer = Some(DebugLogWriter::new(state.config.clone()));
    }
    if let Some(writer) = state.writer.as_ref() {
        let _ = writer.log_for_debugging(message, level);
    }
}

/// `flushDebugLogs` (`debug.ts:198-201`): drain the armed writer's buffer.
pub fn flush_debug_logs() -> std::io::Result<()> {
    process_debug_log().as_ref().map_or(Ok(()), |state| {
        state.writer.as_ref().map_or(Ok(()), DebugLogWriter::flush)
    })
}

/// Tick the buffered path's ~1/sec timer (`bufferedWriter.ts:49-53`): the
/// caller-driven half of `scheduleFlush`, for the run loop to call.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn flush_debug_logs_if_due() -> std::io::Result<()> {
    process_debug_log().as_ref().map_or(Ok(()), |state| {
        state
            .writer
            .as_ref()
            .map_or(Ok(()), DebugLogWriter::flush_if_due)
    })
}

/// The `registerCleanup` half (`debug.ts:190-194`): dispose drains the buffer
/// and the writer stays armed, like legacy's cleanup.
pub fn dispose_debug_logging() -> std::io::Result<()> {
    flush_debug_logs()
}

/// Flush and disarm. The reset seam for tests and re-arming; legacy has no
/// disarm (the process exits), so this is Rust-only surface.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn disarm_debug_logging() -> std::io::Result<()> {
    let flushed = flush_debug_logs();
    *process_debug_log() = None;
    flushed
}

/// `enableDebugLogging` (`debug.ts:64-69`) for the armed process log: returns
/// whether logging was already active. Unarmed, it still flips the runtime
/// flag and answers from the live argv/environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn enable_debug_logging() -> bool {
    let mut guard = process_debug_log();
    match guard.as_mut() {
        Some(state) => state.config.enable_debug_logging(),
        None => DebugLogConfig::from_process("").enable_debug_logging(),
    }
}

















 






























































































































































































































































































































































































































































































































































































































































































































































































































 
