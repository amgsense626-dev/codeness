//! `src/utils/log.ts`'s in-memory error ring and error-log sink contract.
//!
//! Legacy keeps the last 100 errors in `inMemoryErrorLog` (`log.ts:63-84`),
//! forwards every error to an attached `ErrorLogSink` (`:88-135`) and queues
//! events that arrive before the sink is attached. The Rust CLI emits its
//! final run error through [`log_error`]. [`ErrorLogWatermark`] is the
//! turn-scoped reader `QueryEngine.ts:669`/`:1104-1112` uses for
//! `error_during_execution.errors[]`, and [`BufferedWriter`] is the bounded
//! `utils/bufferedWriter.ts` write sink the debug/error log paths share.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// `MAX_IN_MEMORY_ERRORS` (`log.ts:63`).
pub const MAX_IN_MEMORY_ERRORS: usize = 100;

/// Cap on events buffered before sink attachment and during its replay. Legacy's
/// queue is unbounded, which lets an early failure storm grow without limit; a
/// bounded ring keeps the events a late-attached sink can still replay while
/// [`dropped_event_count`] reports the evictions.
pub const MAX_QUEUED_ERROR_EVENTS: usize = 1024;

/// Size ceiling for the default file sink. A long-lived process can otherwise
/// grow `error.log` without bound; rotation keeps at most this much live data
/// plus one older generation.
pub const MAX_ERROR_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// The single older generation kept by [`FileErrorLogSink`].
const ERROR_LOG_BACKUP_SUFFIX: &str = ".1";
/// Kept in a truncated `message` so the record remains valid JSONL and the
/// omitted text is visible to a reader.
const ERROR_LOG_TRUNCATION_MARKER: &str = "[truncated]";

/// Advisory lock held across rotation + append so two processes writing the
/// same `error.log` cannot each rotate (or append into a file the other is
/// renaming). Kept beside the log, separate from it: Windows cannot rename a
/// file that has an open handle, so locking the log itself would defeat the
/// rotation.
const ERROR_LOG_LOCK_SUFFIX: &str = ".lock";
/// A healthy holder only does a metadata check, a rename and an append; a
/// second of grace is ample. Timing out degrades to the previous best-effort
/// behaviour rather than stalling the error path.
const ROTATION_LOCK_WAIT: Duration = Duration::from_secs(1);
const ROTATION_LOCK_POLL: Duration = Duration::from_millis(10);
/// Windows can refuse the rename while an external handle (indexer, AV) has
/// the file open. Retry briefly before the truncate fallback.
const ROTATION_RENAME_ATTEMPTS: usize = 4;
const ROTATION_RENAME_RETRY_DELAY: Duration = Duration::from_millis(10);

// ---------------------------------------------------------------------------
// credential, user-path and terminal redaction for log sinks and display
// ---------------------------------------------------------------------------

/// Identifier fragment matching a credential-bearing key, optionally prefixed
/// (`CLAUDE_CODE_OAUTH_TOKEN`, `x-api-key`, ...). Kept textual so the same
/// scrubber works for JSON, `key=value` env dumps and header lines.
const SENSITIVE_KEY_FRAGMENT: &str = r"(?:[a-z0-9]+[_-])*(?:access[_-]?key(?:[_-]?id)?|secret[_-]?access[_-]?key|private[_-]?key(?:[_-]?(?:pem|value|data|bytes))?|signing[_-]?key|encryption[_-]?key|session[_-]?key|access[_-]?token|refresh[_-]?token|id[_-]?token|oauth[_-]?token|auth[_-]?token|api[_-]?token|bearer[_-]?token|token|api[_-]?key|apikey|client[_-]?(?:secret|certificate)|certificate(?:[_-]?(?:pem|value|data|bytes))?|credentials?|secret|password|passwd|cookie|authorization|signature|sig|set-cookie)";

/// `Authorization: Bearer …` / `Basic …`. Without this the assignment rule
/// below would redact only the scheme word and leave the credential after it.
static AUTH_SCHEME_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:bearer|basic)\s+[A-Za-z0-9._~+/=-]+").expect("auth scheme regex")
});

/// Raw Cookie/Set-Cookie headers can carry multiple pairs; redact through the
/// end of the header line so later pairs are not left behind.
static COOKIE_HEADER_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(cookie|set-cookie)(\s*:\s*)[^\r\n]*").expect("cookie header regex")
});

/// Provider/VCS token shapes that are self-identifying even without a key.
static TOKEN_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:sk-ant-[a-z0-9_-]{8,}|sk-(?:proj-)?[a-z0-9_-]{16,}|(?:sk|rk)_(?:live|test)_[a-z0-9]{16,}|gh[pousr]_[a-z0-9]{16,}|github_pat_[a-z0-9_]{16,}|xox[abprs]-[a-z0-9-]{8,}|AIza[0-9a-z_-]{35}|AKIA[0-9A-Z]{16})\b",
    )
    .expect("token shape regex")
});

/// Raw JWTs carry an OAuth bearer token even when no key name precedes them.
static JWT_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b")
        .expect("jwt shape regex")
});

/// PEM private-key blocks are never useful in a log.
static PRIVATE_KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
        .expect("private key regex")
});

/// A whole home-directory path (`C:\Users\alice\secret`,
/// `\\?\C:\Users\alice\secret`, `/home/alice/.ssh`, `/mnt/c/Users/alice/...`).
/// The account name alone is not enough: project and file names below the home
/// directory are still user paths.
static HOME_USER_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[\s"'=(:])(?:\\\\\?\\)?(?:[a-z]:[\\/]Users[\\/]|/Users/|/home/|/mnt/[a-z]/Users/)[^\s"'<>|,;]*"#,
    )
    .expect("home path regex")
});

/// Terminal escape sequences (CSI and two-byte forms). OSC is handled first
/// because its payload may contain CSI-looking bytes.
static ANSI_OSC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\x1B\].*?(?:\x07|\x1B\\)").expect("osc regex"));
static ANSI_CSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1B\[[0-?]*[ -/]*[@-~]").expect("csi regex"));
static ANSI_TWO_BYTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1B[@-_]").expect("two-byte escape regex"));

/// A sensitive key whose value is quoted (`"access_token": "…"`).
static SENSITIVE_QUOTED_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(["']?\b{}\b["']?\s*[:=]\s*["'])[^"']*(["'])"#,
        SENSITIVE_KEY_FRAGMENT
    ))
    .expect("quoted credential regex")
});

/// A sensitive key whose value is unquoted (`password=hunter2`, `?token=…`).
static SENSITIVE_UNQUOTED_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)(["']?\b{}\b["']?\s*[:=]\s*)([^"'\s,;&}}\)]+)"#,
        SENSITIVE_KEY_FRAGMENT
    ))
    .expect("unquoted credential regex")
});

/// Remove terminal control sequences and dangerous formatting characters
/// without changing ordinary text. This is applied to *displayed* log text,
/// not only disk output: an error string is rendered in the `/logs` pane and
/// may otherwise contain an escape sequence that rewrites the terminal.
pub(crate) fn sanitize_terminal_text(text: &str) -> String {
    let without_osc = ANSI_OSC.replace_all(text, "");
    let without_csi = ANSI_CSI.replace_all(&without_osc, "");
    let without_escape = ANSI_TWO_BYTE.replace_all(&without_csi, "");
    without_escape
        .chars()
        .filter(|character| {
            let code = *character as u32;
            !matches!(code, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f..=0x9f)
                && !matches!(code, 0x202a..=0x202e | 0x2066..=0x2069)
        })
        .collect()
}

/// Replace credentials with `[REDACTED]` before log text is stored or shown.
///
/// The sink receives free-form strings (`error` text, MCP server stderr, debug
/// dumps) that may accidentally carry a bearer header, an OAuth token or a
/// serialized request body. This is deliberately a best-effort textual scrub:
/// false positives cost a little diagnostic detail, while a missed credential
/// is written to a log the user may share. It also strips terminal controls and
/// the account segment of home-directory paths, both of which are unsafe to
/// persist or render.
pub(crate) fn redact_for_log(text: &str) -> String {
    let safe = sanitize_terminal_text(text);
    let private_key = PRIVATE_KEY_BLOCK.replace_all(safe.as_ref(), "[REDACTED_PRIVATE_KEY]");
    let bearer =
        AUTH_SCHEME_VALUE.replace_all(private_key.as_ref(), |captures: &regex::Captures| {
            let matched = captures.get(0).expect("whole match").as_str();
            let scheme = matched.split_whitespace().next().unwrap_or("Bearer");
            format!("{scheme} [REDACTED]")
        });
    let cookies = COOKIE_HEADER_VALUE.replace_all(bearer.as_ref(), |captures: &regex::Captures| {
        format!(
            "{}{}[REDACTED]",
            captures.get(1).expect("header name").as_str(),
            captures.get(2).expect("separator").as_str()
        )
    });
    let shaped = TOKEN_SHAPE.replace_all(cookies.as_ref(), "[REDACTED]");
    let jwt = JWT_SHAPE.replace_all(shaped.as_ref(), "[REDACTED]");
    let quoted = SENSITIVE_QUOTED_VALUE.replace_all(jwt.as_ref(), |captures: &regex::Captures| {
        format!(
            "{}[REDACTED]{}",
            captures.get(1).expect("prefix").as_str(),
            captures.get(2).expect("closing quote").as_str()
        )
    });
    let unquoted =
        SENSITIVE_UNQUOTED_VALUE.replace_all(quoted.as_ref(), |captures: &regex::Captures| {
            let value = captures.get(2).expect("value").as_str();
            if value == "[REDACTED]" {
                captures.get(0).expect("whole match").as_str().to_owned()
            } else {
                format!("{}[REDACTED]", captures.get(1).expect("prefix").as_str())
            }
        });
    HOME_USER_PATH
        .replace_all(unquoted.as_ref(), |captures: &regex::Captures| {
            format!(
                "{}[REDACTED_PATH]",
                captures.get(1).expect("prefix").as_str()
            )
        })
        .into_owned()
}

/// Backwards-compatible name used by auth, plugin, and OAuth call sites.
pub(crate) fn redact_credentials(text: &str) -> String {
    redact_for_log(text)
}

fn key_is_private_content(key: &str) -> bool {
    let normalized = key.trim_matches('_').replace('-', "_").to_ascii_lowercase();
    let compact: String = normalized
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    matches!(
        normalized.as_str(),
        "content"
            | "contents"
            | "file_content"
            | "file_content_text"
            | "prompt"
            | "user_prompt"
            | "system_prompt"
            | "messages"
            | "message"
            | "text"
            | "body"
            | "code"
            | "source"
            | "stdout"
            | "stderr"
            | "tool_input"
            | "tool_result"
            | "input"
            | "output"
            | "file_data"
            | "image_data"
    ) || matches!(
        compact.as_str(),
        "content"
            | "filecontent"
            | "prompt"
            | "userprompt"
            | "systemprompt"
            | "messages"
            | "message"
            | "text"
            | "body"
            | "code"
            | "stdout"
            | "stderr"
            | "toolinput"
            | "toolresult"
            | "filedata"
            | "imagedata"
    ) || normalized.ends_with("_content")
        || normalized.ends_with("_prompt")
        || normalized.ends_with("_messages")
        || normalized.ends_with("_stdout")
        || normalized.ends_with("_stderr")
        || normalized.ends_with("_file_data")
}

fn key_is_credential(key: &str) -> bool {
    let key = key.replace('-', "_").to_ascii_lowercase();
    let compact: String = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect();
    let parts: Vec<&str> = key.split('_').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| {
        matches!(
            *part,
            "token"
                | "secret"
                | "secrets"
                | "password"
                | "passwd"
                | "passphrase"
                | "credential"
                | "credentials"
                | "cookie"
                | "authorization"
                | "signature"
                | "sig"
        )
    }) || parts.windows(2).any(|pair| {
        matches!(
            pair,
            ["api", "key"]
                | ["access", "key"]
                | ["private", "key"]
                | ["secret", "key"]
                | ["signing", "key"]
                | ["encryption", "key"]
                | ["client", "secret"]
                | ["client", "certificate"]
        )
    }) {
        return true;
    }
    [
        "access_token",
        "refresh_token",
        "id_token",
        "oauth_token",
        "auth_token",
        "api_token",
        "bearer_token",
        "token",
        "api_key",
        "apikey",
        "client_secret",
        "secret",
        "password",
        "passwd",
        "cookie",
        "authorization",
        "set_cookie",
        "credential",
        "credentials",
        "signature",
        "sig",
        "private_key",
    ]
    .iter()
    .any(|needle| {
        key == *needle
            || key.starts_with(&format!("{needle}_"))
            || key.ends_with(&format!("_{needle}"))
            || key.ends_with(needle)
            || compact == needle.replace('_', "")
            || compact.ends_with(&needle.replace('_', ""))
    }) || [
        "clientcertificate",
        "privatekey",
        "privatekeypem",
        "privatekeyvalue",
        "privatekeydata",
        "privatekeybytes",
        "certificate",
        "certificatepem",
        "certificatevalue",
        "certificatedata",
        "certificatebytes",
    ]
    .iter()
    .any(|suffix| compact.ends_with(suffix))
}

/// Recursively redact JSON-shaped log metadata. Credential and private-content
/// keys become `[REDACTED]`; every other string still gets the textual scrub
/// for embedded secrets, home paths, and terminal controls.
pub(crate) fn redact_json_for_log(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_for_log(text)),
        Value::Array(items) => Value::Array(items.iter().map(redact_json_for_log).collect()),
        Value::Object(object) => {
            let mut redacted = serde_json::Map::new();
            for (key, value) in object {
                let value = if key_is_credential(key) || key_is_private_content(key) {
                    Value::String("[REDACTED]".to_owned())
                } else {
                    redact_json_for_log(value)
                };
                redacted.insert(key.clone(), value);
            }
            Value::Object(redacted)
        }
        other => other.clone(),
    }
}

/// Redact a captured API request body before it is retained for a debug dump.
/// Valid JSON gets a structural pass so `messages[].content`, prompts, file
/// bodies, and image data are all replaced even when they are nested; arbitrary
/// text still gets the textual scrub.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn redact_api_request_body(request: &str) -> String {
    let scrubbed = redact_for_log(request);
    match serde_json::from_str::<Value>(&scrubbed) {
        Ok(value) => redact_json_for_log(&value).to_string(),
        Err(_) => scrubbed,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorLogEntry {
    pub error: String,
    pub timestamp: String,
    /// Monotonic identity behind [`ErrorLogWatermark`]. `QueryEngine.ts:669`
    /// watermarks by object reference; `lastIndexOf` then finds that exact
    /// entry. The sequence number is the Rust stand-in, and it must not leak
    /// into the JSONL shape `errorLogSink.ts:53-55` writes.
    #[serde(skip)]
    seq: u64,
}

impl ErrorLogEntry {
    /// Safe presentation text for `/logs`; the internal ring retains its
    /// original error for watermark and execution-error semantics.
    pub(crate) fn display_error(&self) -> String {
        redact_for_log(&self.error)
    }
}

/// `ErrorLogSink` (`log.ts:88-96`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait ErrorLogSink: Send + Sync {
    fn log_error(&self, error: &str);
    fn log_mcp_error(&self, server_name: &str, error: &str);
    fn log_mcp_debug(&self, server_name: &str, message: &str);
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn get_errors_path(&self) -> String;
    fn get_mcp_logs_path(&self, server_name: &str) -> String;
}

#[derive(Clone, Debug)]
enum QueuedErrorEvent {
    Error(String),
    McpError(String, String),
    McpDebug(String, String),
}

#[derive(Default)]
struct ErrorLogState {
    entries: VecDeque<ErrorLogEntry>,
    next_seq: u64,
    sink: Option<Arc<dyn ErrorLogSink>>,
    replaying: bool,
    queue: VecDeque<QueuedErrorEvent>,
    /// Events evicted from the bounded queue, oldest first. Reported by
    /// [`dropped_event_count`] so an operator can tell "no sink was attached"
    /// from "the sink was attached only after a flood".
    dropped_events: u64,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    last_api_request: Option<String>,
}

fn state() -> &'static Mutex<ErrorLogState> {
    static STATE: OnceLock<Mutex<ErrorLogState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ErrorLogState::default()))
}

fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// Append to the pending queue, dropping the oldest event once the cap is
/// reached and counting the eviction.
fn enqueue_event(state: &mut ErrorLogState, event: QueuedErrorEvent) {
    if state.queue.len() >= MAX_QUEUED_ERROR_EVENTS {
        state.queue.pop_front();
        state.dropped_events = state.dropped_events.saturating_add(1);
    }
    state.queue.push_back(event);
}

fn push_entry(state: &mut ErrorLogState, error: &str) {
    if state.entries.len() >= MAX_IN_MEMORY_ERRORS {
        state.entries.pop_front();
    }
    state.next_seq += 1;
    state.entries.push_back(ErrorLogEntry {
        // Internal consumers retain the provider's exact message. Queue/sink
        // output is redacted below, and `/logs` uses `display_error`.
        error: error.to_owned(),
        timestamp: now_iso(),
        seq: state.next_seq,
    });
}

/// `logError` (`log.ts:175-207`): append to the ring and forward to the sink,
/// or queue while no sink is attached or its initial replay is incomplete.
pub fn log_error(error: &str) {
    let redacted = redact_for_log(error);
    let mut state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    push_entry(&mut state, error);
    // Clone under the lock, invoke after it is dropped: a sink that logs, reads
    // the ring, or attaches a sink must not deadlock against this mutex.
    let sink = if state.replaying {
        None
    } else {
        state.sink.clone()
    };
    if sink.is_none() {
        enqueue_event(&mut state, QueuedErrorEvent::Error(redacted.clone()));
    }
    drop(state);
    if let Some(sink) = sink {
        sink.log_error(&redacted);
    }
}

/// `logMCPError` (`log.ts:296-311`).
pub fn log_mcp_error(server_name: &str, error: &str) {
    let server_name = redact_for_log(server_name);
    let error = redact_for_log(error);
    let mut state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let sink = if state.replaying {
        None
    } else {
        state.sink.clone()
    };
    if sink.is_none() {
        enqueue_event(
            &mut state,
            QueuedErrorEvent::McpError(server_name.clone(), error.clone()),
        );
    }
    drop(state);
    if let Some(sink) = sink {
        sink.log_mcp_error(&server_name, &error);
    }
}

/// `logMCPDebug` (`log.ts:313-326`).
pub fn log_mcp_debug(server_name: &str, message: &str) {
    let server_name = redact_for_log(server_name);
    let message = redact_for_log(message);
    let mut state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let sink = if state.replaying {
        None
    } else {
        state.sink.clone()
    };
    if sink.is_none() {
        enqueue_event(
            &mut state,
            QueuedErrorEvent::McpDebug(server_name.clone(), message.clone()),
        );
    }
    drop(state);
    if let Some(sink) = sink {
        sink.log_mcp_debug(&server_name, &message);
    }
}

/// `attachErrorLogSink` (`log.ts:105-135`): idempotent; the first sink wins and
/// every queued event is drained into it immediately.
pub fn attach_error_log_sink(sink: Arc<dyn ErrorLogSink>) {
    let mut initial_state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if initial_state.sink.is_some() {
        return;
    }
    initial_state.sink = Some(Arc::clone(&sink));
    initial_state.replaying = true;
    drop(initial_state);

    // A panic must not leave later events queued behind a replay that no longer
    // has a thread to drain it. Keep the pending queue and allow a new attach.
    let mut replay = ErrorLogReplayGuard { active: true };
    loop {
        let event = {
            let mut state = state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(event) = state.queue.pop_front() else {
                state.replaying = false;
                replay.active = false;
                return;
            };
            event
        };
        match event {
            QueuedErrorEvent::Error(error) => sink.log_error(&error),
            QueuedErrorEvent::McpError(server, error) => sink.log_mcp_error(&server, &error),
            QueuedErrorEvent::McpDebug(server, message) => sink.log_mcp_debug(&server, &message),
        }
    }
}

struct ErrorLogReplayGuard {
    active: bool,
}

impl Drop for ErrorLogReplayGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let sink = {
            let mut state = state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.replaying = false;
            state.sink.take()
        };
        drop(sink);
    }
}

/// Number of events dropped from the pending queue because it was full. Stays
/// monotonic for the process lifetime (the queue is only drained, never reset
/// in production).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dropped_event_count() -> u64 {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .dropped_events
}

/// Default file sink: append-only JSONL at `path` (normally the config
/// directory's `error.log`).
struct FileErrorLogSink {
    path: PathBuf,
    /// Rotate before an append would push the live file past this size. Each
    /// serialized JSONL record, including its newline, has the same hard cap.
    max_bytes: u64,
    /// Serializes appends so concurrent callbacks cannot interleave one JSONL
    /// line with another. This is the sink's own lock, distinct from the module
    /// state mutex (which callbacks no longer hold). Rotation renames, it does
    /// not copy, so the lock is never held across a 5 MiB read/write.
    write_lock: Mutex<()>,
}

/// RAII holder for the cross-process rotation lock. The OS releases the lock
/// when the handle closes, so a crashed writer cannot leave a stale lock.
struct RotationLock {
    file: fs::File,
}

impl Drop for RotationLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl FileErrorLogSink {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            max_bytes: MAX_ERROR_LOG_BYTES,
            write_lock: Mutex::new(()),
        }
    }

    fn serialize_entry(mut entry: Value, max_bytes: u64) -> Option<String> {
        // JSON escaping can only increase the length. Skip the full encoding
        // when even the raw message alone exceeds the file budget.
        if entry.get("message")?.as_str()?.len() as u64 <= max_bytes {
            let mut line = serde_json::to_string(&entry).ok()?;
            line.push('\n');
            if line.len() as u64 <= max_bytes {
                return Some(line);
            }
        }

        let Value::String(original) = entry.get_mut("message")?.take() else {
            return None;
        };
        let mut render = |prefix_len: usize| {
            let mut message =
                String::with_capacity(prefix_len.saturating_add(ERROR_LOG_TRUNCATION_MARKER.len()));
            message.push_str(&original[..prefix_len]);
            message.push_str(ERROR_LOG_TRUNCATION_MARKER);
            *entry.get_mut("message")? = Value::String(message);
            let mut candidate = serde_json::to_string(&entry).ok()?;
            candidate.push('\n');
            Some(candidate)
        };

        let mut best = render(0)?;
        let budget = max_bytes.checked_sub(best.len() as u64)?;
        let mut low = 0;
        let mut high = original.floor_char_boundary(usize::try_from(budget).unwrap_or(usize::MAX));
        // Both bounds are inclusive UTF-8 boundaries. Rounding a midpoint
        // into the final character up to high must still test that prefix.
        while low < high {
            let middle = original.ceil_char_boundary(low + (high - low).div_ceil(2));
            let candidate = render(middle)?;
            if candidate.len() as u64 <= max_bytes {
                low = middle;
                best = candidate;
            } else {
                high = original.floor_char_boundary(middle - 1);
            }
        }
        Some(best)
    }

    fn append(&self, entry: Value) {
        // Serialize and create the parent before taking the write lock: neither
        // touches shared state, and doing it here keeps the locked region to the
        // size check, a possible rename, and the append itself.
        let Some(line) = Self::serialize_entry(entry, self.max_bytes) else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The in-process mutex serializes threads; the file lock serializes
        // processes sharing this log. Both are needed: a second process has its
        // own mutex, and the size check → rename → append sequence is not atomic
        // on the filesystem. Acquisition failure degrades to the old
        // best-effort behaviour rather than dropping the log line.
        let _cross_process = Self::acquire_rotation_lock(&self.path, ROTATION_LOCK_WAIT);
        if !self.rotate_if_needed(line.len() as u64) {
            return;
        }
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// `<path>.lock`, held by [`RotationLock`] over rotation + append.
    fn rotation_lock_path(path: &Path) -> PathBuf {
        let mut lock = path.to_path_buf().into_os_string();
        lock.push(ERROR_LOG_LOCK_SUFFIX);
        PathBuf::from(lock)
    }

    /// Take the cross-process rotation lock, waiting up to `wait`. `None` means
    /// advisory locking is unavailable or the wait expired; callers proceed
    /// unsynchronized, exactly as before the lock existed.
    fn acquire_rotation_lock(path: &Path, wait: Duration) -> Option<RotationLock> {
        let lock_path = Self::rotation_lock_path(path);
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .ok()?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(RotationLock { file }),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(ROTATION_LOCK_POLL);
                }
                Err(_) => return None,
            }
        }
    }

    /// Move the live file to `<path>.1` when appending `incoming` bytes would
    /// exceed [`Self::max_bytes`]. Only one older generation is kept: a
    /// previous `.1` is replaced. Rename is O(1), so this does not turn the
    /// write lock into a blocking copy of the log. Returns whether appending
    /// can proceed without knowingly exceeding the live-file budget.
    ///
    /// If the rename still fails after a short retry (for example an external
    /// handle keeps the file open on Windows), truncating preserves the size
    /// bound instead of letting the log grow without limit. A crash between
    /// the two steps leaves at most one generation missing, which is the same
    /// loss the size cap implies.
    fn rotate_if_needed(&self, incoming: u64) -> bool {
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        if metadata.len() == 0 || metadata.len().saturating_add(incoming) <= self.max_bytes {
            return true;
        }
        let mut backup = self.path.clone().into_os_string();
        backup.push(ERROR_LOG_BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        // rename replaces an existing backup. Deleting it first would lose
        // both generations if the live file is locked against renames and
        // the truncate fallback below succeeds.
        for attempt in 0..ROTATION_RENAME_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(ROTATION_RENAME_RETRY_DELAY);
            }
            if fs::rename(&self.path, &backup).is_ok() {
                return true;
            }
        }
        // Still bounded even when the rename cannot happen: truncating
        // trades the older generation for the size cap. The caller holds
        // the cross-process lock (when available), so no peer appends in
        // the middle of this fallback. If truncation fails too, the caller
        // drops this record instead of appending past the cap.
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)
            .is_ok()
    }

    fn now_seconds() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
pub(crate) fn file_error_log_sink_for_test(path: PathBuf, max_bytes: u64) -> Arc<dyn ErrorLogSink> {
    Arc::new(FileErrorLogSink {
        path,
        max_bytes,
        write_lock: Mutex::new(()),
    })
}

impl ErrorLogSink for FileErrorLogSink {
    fn log_error(&self, error: &str) {
        self.append(json!({
            "timestamp": Self::now_seconds(),
            "type": "error",
            "message": redact_for_log(error),
        }));
    }

    fn log_mcp_error(&self, server_name: &str, error: &str) {
        self.append(json!({
            "timestamp": Self::now_seconds(),
            "type": "mcp_error",
            "server": redact_for_log(server_name),
            "message": redact_for_log(error),
        }));
    }

    fn log_mcp_debug(&self, server_name: &str, message: &str) {
        self.append(json!({
            "timestamp": Self::now_seconds(),
            "type": "mcp_debug",
            "server": redact_for_log(server_name),
            "message": redact_for_log(message),
        }));
    }

    fn get_errors_path(&self) -> String {
        self.path.display().to_string()
    }

    fn get_mcp_logs_path(&self, server_name: &str) -> String {
        let safe: String = server_name
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                    character
                } else {
                    '_'
                }
            })
            .collect();
        self.path
            .with_file_name(format!("mcp-{safe}.log"))
            .display()
            .to_string()
    }
}

/// Install the append-only JSONL sink at `path`, replaying anything queued
/// before this call. Idempotent like [`attach_error_log_sink`].
pub fn attach_default_file_sink(path: PathBuf) {
    attach_error_log_sink(Arc::new(FileErrorLogSink::new(path)));
}

/// `getInMemoryErrors` (`log.ts:160-170`): the ring in chronological order.
pub fn in_memory_errors() -> Vec<ErrorLogEntry> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entries
        .iter()
        .cloned()
        .collect()
}

/// `captureAPIRequest` (`log.ts:147-152`): keep the last request body for the
/// debug dump. Returns the previous value, like a small store.
///
/// The body is stored redacted: it may carry an authorization header, a
/// refresh token or a provider key, and a later debug dump is a place those
/// must not reappear verbatim. Non-credential content (model, messages) is
/// preserved for diagnosis.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn capture_api_request(request: &str) -> Option<String> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .last_api_request
        .replace(redact_api_request_body(request))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn last_api_request() -> Option<String> {
    state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .last_api_request
        .clone()
}

/// `withDiagnosticsTiming` (`src/utils/diagLogs.ts:72-92`): log
/// `{event}_started` before the operation and `{event}_completed` with
/// `duration_ms` after it, or `{event}_failed` at error level when it returns
/// an error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn with_diagnostics_timing<T, E>(
    event: &str,
    run: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    with_diagnostics_timing_with(event, run, |_| Value::Object(Default::default()))
}

/// [`with_diagnostics_timing`] with legacy's `getData` callback. Its object is
/// spread after `duration_ms`, so an extra `duration_ms` key would overwrite
/// the measured one, exactly like the JS spread.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn with_diagnostics_timing_with<T, E>(
    event: &str,
    run: impl FnOnce() -> Result<T, E>,
    get_data: impl FnOnce(&T) -> Value,
) -> Result<T, E> {
    let started = Instant::now();
    crate::diagnostics::log_for_diagnostics_no_pii("info", &format!("{event}_started"), json!({}));
    match run() {
        Ok(result) => {
            let mut data = json!({"duration_ms": started.elapsed().as_millis() as u64});
            if let Value::Object(extra) = get_data(&result)
                && let Some(object) = data.as_object_mut()
            {
                object.extend(extra);
            }
            crate::diagnostics::log_for_diagnostics_no_pii(
                "info",
                &format!("{event}_completed"),
                data,
            );
            Ok(result)
        }
        Err(error) => {
            crate::diagnostics::log_for_diagnostics_no_pii(
                "error",
                &format!("{event}_failed"),
                json!({"duration_ms": started.elapsed().as_millis() as u64}),
            );
            Err(error)
        }
    }
}

/// `createBufferedWriter` options (`bufferedWriter.ts:9-22`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferedWriterOptions {
    /// Kept for parity with `flushIntervalMs`; Rust has no event loop to run
    /// the `setTimeout`. [`BufferedWriter::flush_if_due`] is the caller-driven
    /// half of `scheduleFlush` (`:59-63`).
    pub flush_interval_ms: u64,
    pub max_buffer_size: usize,
    /// `Infinity` in legacy; `usize::MAX` is the same "never reached" cap.
    pub max_buffer_bytes: usize,
    pub immediate_mode: bool,
}

impl Default for BufferedWriterOptions {
    fn default() -> Self {
        Self {
            flush_interval_ms: 1000,
            max_buffer_size: 100,
            max_buffer_bytes: usize::MAX,
            immediate_mode: false,
        }
    }
}

#[derive(Default)]
struct WriterState {
    chunks: Vec<String>,
    buffer_utf16_len: usize,
    deadline: Option<Instant>,
}

impl WriterState {
    fn at_capacity(&self, options: BufferedWriterOptions) -> bool {
        self.chunks.len() >= options.max_buffer_size
            || self.buffer_utf16_len >= options.max_buffer_bytes
    }
}

/// `createBufferedWriter` (`bufferedWriter.ts:9-100`): chunk coalescing with a
/// count cap and a byte cap.
///
/// Legacy detaches the buffer synchronously on overflow and defers only the
/// `writeFn` call to `setImmediate`. That deferral is a Node latency device
/// with no Rust analogue; ordering and content are the same, so overflow
/// writes synchronously here. A failed write keeps the batch (legacy throws
/// before `buffer = []`), which makes [`BufferedWriter::flush`] a retry.
pub struct BufferedWriter {
    write_fn: Box<dyn Fn(&str) -> io::Result<()> + Send + Sync>,
    options: BufferedWriterOptions,
    state: Mutex<WriterState>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BufferedWriter {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(write_fn: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self::with_options(write_fn, BufferedWriterOptions::default())
    }

    pub fn with_options(
        write_fn: impl Fn(&str) -> io::Result<()> + Send + Sync + 'static,
        options: BufferedWriterOptions,
    ) -> Self {
        Self {
            write_fn: Box::new(write_fn),
            options,
            state: Mutex::new(WriterState::default()),
        }
    }

    /// `write` (`bufferedWriter.ts:85-96`).
    pub fn write(&self, content: &str) -> io::Result<()> {
        if self.options.immediate_mode {
            return (self.write_fn)(content);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A failed overflow flush leaves the full batch pending. Retry it
        // before accepting more data, since debug logging ignores I/O errors.
        if state.at_capacity(self.options) {
            Self::flush_locked(&self.write_fn, &mut state)?;
        }
        state.chunks.push(content.to_owned());
        // JS `content.length` counts UTF-16 code units, not chars.
        state.buffer_utf16_len += content.encode_utf16().count();
        if state.deadline.is_none() {
            state.deadline =
                Instant::now().checked_add(Duration::from_millis(self.options.flush_interval_ms));
        }
        if state.at_capacity(self.options) {
            return Self::flush_locked(&self.write_fn, &mut state);
        }
        Ok(())
    }

    /// The timer half of `scheduleFlush` (`bufferedWriter.ts:59-63`): flushes
    /// once `flush_interval_ms` has elapsed since the first buffered chunk.
    pub fn flush_if_due(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Self::flush_locked(&self.write_fn, &mut state);
        }
        Ok(())
    }

    /// `flush` (`bufferedWriter.ts:44-53`): one write for everything buffered.
    /// An empty buffer never calls `writeFn`.
    pub fn flush(&self) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::flush_locked(&self.write_fn, &mut state)
    }

    /// `dispose` (`bufferedWriter.ts:97-99`).
    pub fn dispose(&self) -> io::Result<()> {
        self.flush()
    }

    pub fn pending_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .chunks
            .len()
    }

    fn flush_locked(
        write_fn: &(dyn Fn(&str) -> io::Result<()> + Send + Sync),
        state: &mut WriterState,
    ) -> io::Result<()> {
        if state.chunks.is_empty() {
            return Ok(());
        }
        write_fn(&state.chunks.join(""))?;
        state.chunks.clear();
        state.buffer_utf16_len = 0;
        state.deadline = None;
        Ok(())
    }
}

/// `getInMemoryErrors().at(-1)` (`QueryEngine.ts:669`), collapsed to the
/// entry's identity. `None` means the ring was empty when captured, which
/// legacy treats like a missing entry (`start = 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ErrorLogWatermark(Option<u64>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn error_log_watermark() -> ErrorLogWatermark {
    let state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ErrorLogWatermark(state.entries.back().map(|entry| entry.seq))
}

/// `errors[]` slicing (`QueryEngine.ts:1104-1112`): entries logged after the
/// watermark, or every entry when the watermark's entry has rotated out of the
/// 100-slot ring (`lastIndexOf` returns -1, and `-1 + 1` is the fallback 0).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn errors_since(watermark: ErrorLogWatermark) -> Vec<String> {
    let state = state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let start = match watermark.0 {
        Some(seq) => state
            .entries
            .iter()
            .position(|entry| entry.seq == seq)
            .map_or(0, |index| index + 1),
        None => 0,
    };
    state
        .entries
        .iter()
        .skip(start)
        .map(|entry| entry.error.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textual_redaction_covers_certificate_and_private_key_field_variants() {
        for text in [
            r#"clientCertificate: "synthetic-client-cert""#,
            r#"client_certificate=synthetic-client-cert"#,
            r#"privateKeyPem: "synthetic-private-key""#,
            r#"private_key_pem=synthetic-private-key"#,
            r#"certificateData: "synthetic-certificate-data""#,
        ] {
            let redacted = redact_for_log(text);
            assert!(!redacted.contains("synthetic-client-cert"), "{redacted}");
            assert!(!redacted.contains("synthetic-private-key"), "{redacted}");
            assert!(
                !redacted.contains("synthetic-certificate-data"),
                "{redacted}"
            );
            assert!(redacted.contains("[REDACTED]"), "{redacted}");
        }
    }

    #[test]
    fn json_log_redaction_covers_certificate_fields() {
        let redacted = redact_json_for_log(&json!({
            "clientCertificate": "synthetic-client-cert",
            "privateKeyPem": "synthetic-private-key",
            "certificateData": "synthetic-certificate-data",
        }));
        let rendered = redacted.to_string();
        assert!(!rendered.contains("synthetic-client-cert"));
        assert!(!rendered.contains("synthetic-private-key"));
        assert!(!rendered.contains("synthetic-certificate-data"));
    }

    #[test]
    fn failed_overflow_retries_the_same_bounded_batch_before_new_data() {
        for (max_buffer_size, max_buffer_bytes) in [(2, usize::MAX), (100, 3)] {
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let calls = Arc::clone(&attempts);
            let writer = BufferedWriter::with_options(
                move |text| {
                    let mut calls = calls.lock().unwrap();
                    calls.push(text.to_owned());
                    if calls.len() <= 2 {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    Ok(())
                },
                BufferedWriterOptions {
                    max_buffer_size,
                    max_buffer_bytes,
                    ..Default::default()
                },
            );
            writer.write("🦀").unwrap();
            for text in ["b", "rejected"] {
                let error = writer.write(text).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert_eq!(writer.pending_len(), 2);
            }
            writer.write("c").unwrap();
            writer.flush().unwrap();
            assert_eq!(*attempts.lock().unwrap(), ["🦀b", "🦀b", "🦀b", "c"]);
        }
    }

    #[test]
    fn truncated_jsonl_keeps_the_longest_fitting_utf8_prefix() {
        for prefix in ["a", "a\n", "a🦀", "a\n🦀"] {
            let entry = json!({"message": format!("{prefix}🦀0123456789")});
            let expected = json!({"message": format!("{prefix}[truncated]")});
            let line = format!("{expected}\n");
            let actual = FileErrorLogSink::serialize_entry(entry, line.len() as u64).unwrap();
            assert_eq!(actual, line);
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_live_log_preserves_backup_until_rotation_can_replace_it() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("error.log");
        let backup = dir.path().join("error.log.1");
        fs::write(&backup, "older").unwrap();
        fs::write(&path, [b'x'; 96]).unwrap();
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(3) // Allow writes, deny rename/delete.
            .open(&path)
            .unwrap();
        let sink = file_error_log_sink_for_test(path.clone(), 96);
        sink.log_error("first");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "older");
        let first = fs::read_to_string(&path).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap()["message"],
            "first"
        );

        drop(reader);
        sink.log_error("second");
        assert_eq!(fs::read_to_string(&backup).unwrap(), first);
        let second = fs::read_to_string(path).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&second).unwrap()["message"],
            "second"
        );
    }
}
