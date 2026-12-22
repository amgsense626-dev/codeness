//! Port of `src/bridge/sessionRunner.ts` (550 lines) and
//! `src/bridge/createSession.ts` (384 lines).
//!
//! This module is intentionally self-contained: it imports only `std` and
//! `serde`/`serde_json`, and defines its own copies of the `types.ts` shapes
//! (`SessionActivity`, `SessionHandle`, `SessionSpawner`, ...). The sibling
//! bridge modules (`bridge_main.rs`, `bridge_repl.rs`, `bridge_api.rs`) are
//! owned by parallel lanes, so nothing here imports their internals. See
//! `.loop/r92-session-runner/LANE-NOTE.md` for the wiring point and for the
//! exact list of seams.
//!
//! The production Remote Control host uses this spawner for argv/environment
//! construction, child I/O pumping, cancellation, and exit observation.

#[cfg(test)]
#[path = "session_runner/tests.rs"]
mod tests;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ─── Constants (`sessionRunner.ts:16-17`) ───────────────────────────────────

/// `MAX_ACTIVITIES` (`sessionRunner.ts:16`).
pub const MAX_ACTIVITIES: usize = 10;
/// `MAX_STDERR_LINES` (`sessionRunner.ts:17`).
pub const MAX_STDERR_LINES: usize = 10;
/// Maximum UTF-8 payload bytes retained while reading one child stdout/stderr
/// row. The newline and an optional CR before it are not part of the payload.
/// This is a per-row bound, not a limit on the total transcript size.
const MAX_SESSION_ROW_BYTES: usize = 1024 * 1024;

// ─── Types mirrored from `src/bridge/types.ts` ──────────────────────────────

/// `SessionDoneStatus` (`types.ts:53`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionDoneStatus {
    Completed,
    Failed,
    Interrupted,
}

impl SessionDoneStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SessionDoneStatus::Completed => "completed",
            SessionDoneStatus::Failed => "failed",
            SessionDoneStatus::Interrupted => "interrupted",
        }
    }
}

/// `SessionActivityType` (`types.ts:55`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityType {
    ToolStart,
    Text,
    Result,
    Error,
}

/// `SessionActivity` (`types.ts:57-61`). `timestamp` is `Date.now()` in
/// milliseconds, an `i64` here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionActivity {
    #[serde(rename = "type")]
    pub kind: SessionActivityType,
    /// e.g. "Editing src/foo.ts", "Reading package.json".
    pub summary: String,
    pub timestamp: i64,
}

/// `SessionSpawnOpts` (`types.ts:192-207`). The callback is an `Arc` so the
/// options stay cheap to clone.
#[derive(Clone)]
pub struct SessionSpawnOpts {
    pub session_id: String,
    pub sdk_url: String,
    pub access_token: String,
    /// When true, spawn with the CCR v2 env vars.
    pub use_ccr_v2: bool,
    /// Required when `use_ccr_v2` is true (legacy type says so; not enforced).
    pub worker_epoch: Option<u64>,
    /// Fires once with the text of the first real user message seen on the
    /// child's stdout (`--replay-user-messages`).
    pub on_first_user_message: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

impl std::fmt::Debug for SessionSpawnOpts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSpawnOpts")
            .field("session_id", &self.session_id)
            .field("sdk_url", &self.sdk_url)
            .field("access_token", &"<redacted>")
            .field("use_ccr_v2", &self.use_ccr_v2)
            .field("worker_epoch", &self.worker_epoch)
            .field(
                "on_first_user_message",
                &self.on_first_user_message.is_some(),
            )
            .finish()
    }
}

/// A `control_request` emitted by the child CLI when it needs permission for a
/// **specific** tool invocation (`sessionRunner.ts:33-43`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    #[serde(rename = "type")]
    pub kind: String,
    pub request_id: String,
    pub request: PermissionRequestInner,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequestInner {
    pub subtype: String,
    pub tool_name: String,
    pub input: Value,
    pub tool_use_id: String,
}

/// Lenient constructor matching legacy's `parsed as PermissionRequest` cast:
/// the whole parsed line is passed through and missing fields read as empty
/// values rather than dropping the request.
pub fn permission_request_from_value(value: &Value) -> PermissionRequest {
    let obj = value.as_object();
    let request = obj
        .and_then(|o| o.get("request"))
        .and_then(|v| v.as_object());
    PermissionRequest {
        kind: string_or(obj, "type", ""),
        request_id: string_or(obj, "request_id", ""),
        request: PermissionRequestInner {
            subtype: string_or(request, "subtype", ""),
            tool_name: string_or(request, "tool_name", ""),
            input: request
                .and_then(|o| o.get("input"))
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
            tool_use_id: string_or(request, "tool_use_id", ""),
        },
    }
}

fn string_or(obj: Option<&Map<String, Value>>, key: &str, default: &str) -> String {
    obj.and_then(|o| o.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_owned()
}

// ─── Clock seam ─────────────────────────────────────────────────────────────

/// Legacy calls `Date.now()`. Tests inject a fixed clock so timestamps are
/// deterministic.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Production clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

// ─── JS-semantics helpers ───────────────────────────────────────────────────

/// `x == null` in JavaScript: true for `undefined` (absent) and `null`.
fn is_nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// JavaScript truthiness for JSON values. Arrays and objects are *always*
/// truthy in JS (including empty ones).
fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map_or(true, |f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn js_truthy_opt(v: Option<&Value>) -> bool {
    match v {
        Some(v) => js_truthy(v),
        None => false,
    }
}

/// `String(x)` for the JSON values we interpolate into debug text.
fn js_value_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_string(n),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_value_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn js_number_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    if let Some(f) = n.as_f64() {
        // `String(1.0)` is `"1"` in JS; serde_json would print `1.0`.
        if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 {
            return format!("{}", f as i64);
        }
        return format!("{f}");
    }
    n.to_string()
}

/// UTF-16 length, matching `String.prototype.length`.
fn js_len_utf16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `String.prototype.slice(0, n)` for the ASCII/non-astral case. A split
/// surrogate pair is dropped rather than emitted as a lone surrogate (Rust
/// strings cannot hold one); this is the only divergence and only affects
/// astral characters exactly on the boundary.
fn truncate_utf16(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in s.chars() {
        let w = ch.len_utf16();
        if units + w > n {
            break;
        }
        out.push(ch);
        units += w;
    }
    out
}

// ─── `sessionRunner.ts` helpers ─────────────────────────────────────────────

/// Sanitize a session ID for file names (`sessionRunner.ts:24-26`). JS's
/// regex replaces one underscore per UTF-16 code unit, so an astral character
/// becomes two underscores; this reproduces that.
pub fn safe_filename_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for ch in id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            for _ in 0..ch.len_utf16() {
                out.push('_');
            }
        }
    }
    out
}

/// Tool name → human-readable verb (`sessionRunner.ts:70-89`).
pub fn tool_verbs() -> &'static [(&'static str, &'static str)] {
    &[
        ("Read", "Reading"),
        ("Write", "Writing"),
        ("Edit", "Editing"),
        ("MultiEdit", "Editing"),
        ("Bash", "Running"),
        ("Glob", "Searching"),
        ("Grep", "Searching"),
        ("WebFetch", "Fetching"),
        ("WebSearch", "Searching"),
        ("Task", "Running task"),
        ("FileReadTool", "Reading"),
        ("FileWriteTool", "Writing"),
        ("FileEditTool", "Editing"),
        ("GlobTool", "Searching"),
        ("GrepTool", "Searching"),
        ("BashTool", "Running"),
        ("NotebookEditTool", "Editing notebook"),
        ("LSP", "LSP"),
    ]
}

fn tool_verb(name: &str) -> String {
    tool_verbs()
        .iter()
        .find(|(k, _)| *k == name)
        .map_or_else(|| name.to_owned(), |(_, v)| (*v).to_owned())
}

/// First non-nullish property among `keys` (`??` semantics: a present empty
/// string stops the fallback, `null`/absent does not).
fn first_non_nullish<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let obj = input.as_object()?;
    for key in keys {
        if let Some(v) = obj.get(*key)
            && !matches!(v, Value::Null)
        {
            return Some(v);
        }
    }
    None
}

/// `toolSummary` (`sessionRunner.ts:91-105`).
pub fn tool_summary(name: &str, input: &Value) -> String {
    let verb = tool_verb(name);

    // `file_path ?? filePath ?? pattern ?? command?.slice(0,60) ?? url ?? query`
    // The `??` chain stops at the first non-nullish value; only `command` is
    // truncated (legacy calls `?.slice(0, 60)` on it).
    enum Target<'a> {
        Command(&'a Value),
        Other(&'a Value),
    }
    let target = if let Some(v) = first_non_nullish(input, &["file_path", "filePath", "pattern"]) {
        Some(Target::Other(v))
    } else if let Some(v) = first_non_nullish(input, &["command"]) {
        Some(Target::Command(v))
    } else {
        first_non_nullish(input, &["url", "query"]).map(Target::Other)
    };

    // `if (target)` tests JavaScript truthiness of the *raw* value, so `0`,
    // `false` and `""` fall through to just the verb, while `[]` is truthy
    // and renders as an empty string (`"Read "`).
    match target {
        Some(Target::Command(v)) if js_truthy(v) => {
            format!("{verb} {}", truncate_utf16(&js_value_string(v), 60))
        }
        Some(Target::Other(v)) if js_truthy(v) => {
            format!("{verb} {}", js_value_string(v))
        }
        _ => verb,
    }
}

/// Build a short preview of tool input for debug logging
/// (`sessionRunner.ts:236-246`). Property order is `serde_json`'s default
/// `BTreeMap` order (alphabetical), not the child's JSON insertion order —
/// the one debug-string divergence, documented in LANE-NOTE.
pub fn input_preview(input: &Value) -> String {
    let Some(obj) = input.as_object() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for (key, val) in obj {
        if let Value::String(s) = val {
            parts.push(format!("{key}=\"{}\"", truncate_utf16(s, 100)));
        }
        if parts.len() >= 3 {
            break;
        }
    }
    parts.join(" ")
}

/// `debugTruncate` (`src/bridge/debugUtils.ts:37-43`).
pub fn debug_truncate(s: &str) -> String {
    const DEBUG_MSG_LIMIT: usize = 2000;
    let flat = s.replace('\n', "\\n");
    let len = js_len_utf16(&flat);
    if len <= DEBUG_MSG_LIMIT {
        flat
    } else {
        format!(
            "{}... ({} chars)",
            truncate_utf16(&flat, DEBUG_MSG_LIMIT),
            len
        )
    }
}

/// `extractActivities` (`sessionRunner.ts:107-200`).
pub fn extract_activities(
    line: &str,
    session_id: &str,
    now_ms: i64,
    on_debug: &dyn Fn(&str),
) -> Vec<SessionActivity> {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(msg) = parsed.as_object() else {
        return Vec::new();
    };
    let mut activities = Vec::new();
    let msg_type = msg.get("type").and_then(|v| v.as_str());

    match msg_type {
        Some("assistant") => {
            let Some(message) = msg.get("message").and_then(|v| v.as_object()) else {
                return activities;
            };
            let Some(Value::Array(content)) = message.get("content") else {
                return activities;
            };
            for block in content {
                let Some(b) = block.as_object() else {
                    continue;
                };
                match b.get("type").and_then(|v| v.as_str()) {
                    Some("tool_use") => {
                        let name = match b.get("name") {
                            Some(v) if !matches!(v, Value::Null) => js_value_string(v),
                            _ => "Tool".to_owned(),
                        };
                        let input = b
                            .get("input")
                            .filter(|v| !matches!(v, Value::Null))
                            .cloned()
                            .unwrap_or(Value::Object(Map::new()));
                        let summary = tool_summary(&name, &input);
                        activities.push(SessionActivity {
                            kind: SessionActivityType::ToolStart,
                            summary,
                            timestamp: now_ms,
                        });
                        on_debug(&format!(
                            "[bridge:activity] sessionId={} tool_use name={} {}",
                            session_id,
                            name,
                            input_preview(&input)
                        ));
                    }
                    Some("text") => {
                        // Legacy reads `b.text ?? ''` and then `.length`; only
                        // strings (and arrays, pathologically) reach the push.
                        let text = match b.get("text") {
                            Some(Value::String(s)) => s.clone(),
                            _ => String::new(),
                        };
                        if !text.is_empty() {
                            activities.push(SessionActivity {
                                kind: SessionActivityType::Text,
                                summary: truncate_utf16(&text, 80),
                                timestamp: now_ms,
                            });
                            on_debug(&format!(
                                "[bridge:activity] sessionId={} text \"{}\"",
                                session_id,
                                truncate_utf16(&text, 100)
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            let subtype = msg.get("subtype");
            if subtype.and_then(|v| v.as_str()) == Some("success") {
                activities.push(SessionActivity {
                    kind: SessionActivityType::Result,
                    summary: "Session completed".to_owned(),
                    timestamp: now_ms,
                });
                on_debug(&format!(
                    "[bridge:activity] sessionId={session_id} result subtype=success"
                ));
            } else if js_truthy_opt(subtype) {
                let subtype_string = subtype.map_or_default(js_value_string);
                let errors = msg.get("errors");
                let first_error = errors
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .filter(|v| !matches!(v, Value::Null))
                    .map(js_value_string);
                let error_summary =
                    first_error.unwrap_or_else(|| format!("Error: {subtype_string}"));
                activities.push(SessionActivity {
                    kind: SessionActivityType::Error,
                    summary: error_summary.clone(),
                    timestamp: now_ms,
                });
                on_debug(&format!(
                    "[bridge:activity] sessionId={session_id} result subtype={subtype_string} error=\"{error_summary}\""
                ));
            } else {
                // Legacy interpolates `subtype=undefined` when the property is
                // absent; `null` prints as `subtype=null`.
                let rendered = match subtype {
                    None => "undefined".to_owned(),
                    Some(v) => js_value_string(v),
                };
                on_debug(&format!(
                    "[bridge:activity] sessionId={session_id} result subtype={rendered}"
                ));
            }
        }
        _ => {}
    }

    activities
}

/// `extractUserMessageText` (`sessionRunner.ts:207-234`). Returns the trimmed
/// text of a real human-authored message, or `None` so the caller keeps
/// waiting.
pub fn extract_user_message_text(msg: &Value) -> Option<String> {
    let obj = msg.as_object()?;
    if !is_nullish(obj.get("parent_tool_use_id")) {
        return None;
    }
    if js_truthy_opt(obj.get("isSynthetic")) || js_truthy_opt(obj.get("isReplay")) {
        return None;
    }

    let content = obj
        .get("message")
        .and_then(|m| m.as_object())
        .and_then(|m| m.get("content"));
    let text: Option<String> = match content {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(blocks)) => {
            // Legacy breaks at the first block whose `type` is `text`, even
            // when its `text` field is missing.
            let mut found: Option<Option<String>> = None;
            for block in blocks {
                let Some(b) = block.as_object() else {
                    continue;
                };
                if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                    found = Some(b.get("text").and_then(|v| v.as_str()).map(str::to_owned));
                    break;
                }
            }
            found.flatten()
        }
        _ => None,
    };

    let trimmed = text?.trim().to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

// ─── Process seam ───────────────────────────────────────────────────────────
//
// The OS-level `child_process.spawn` call is the one unported seam. The
// production adapter (std::process::Command + threads) belongs to whichever
// lane owns process wiring; everything above it — argument/env construction,
// debug/transcript files, event routing, teardown — is ported and tested here
// against mock implementations.

/// Everything legacy passes to `spawn` (`sessionRunner.ts:335-340`).
#[derive(Debug, Clone, PartialEq)]
pub struct ChildSpec {
    pub exec_path: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    /// `windowsHide: true`.
    pub windows_hide: bool,
}

/// The subset of Node's `close` event this port observes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildExit {
    /// `code` is `null` when the child was terminated by a signal.
    pub code: Option<i32>,
    pub signal: Option<String>,
}

/// A spawned child. The adapter decides how streams map onto the Node
/// `ChildProcess` contract; this port only needs the pieces
/// `sessionRunner.ts` uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait ChildProcess: Send + Sync {
    fn pid(&self) -> Option<u32>;
    fn take_stdout(&self) -> Option<Box<dyn BufRead + Send>>;
    fn take_stderr(&self) -> Option<Box<dyn BufRead + Send>>;
    fn take_stdin(&self) -> Option<Box<dyn Write + Send>>;
    /// `child.kill()` / `child.kill('SIGTERM')`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn terminate(&self);
    /// `child.kill('SIGKILL')`.
    fn force_terminate(&self);
    /// Blocking `close` wait. Must not hold an internal lock that `terminate`
    /// also needs (the allocator lane's adapter is responsible for that).
    fn wait(&self) -> ChildExit;
}

/// The spawner seam (`child_process.spawn`). `Err(String)` is the Node
/// `'error'` event; legacy's `safeSpawn` observes that event rather than a
/// synchronous throw, and so does this port (the handle resolves `failed`).
pub trait ProcessSpawn: Send + Sync {
    fn spawn(&self, spec: &ChildSpec) -> Result<Box<dyn ChildProcess>, String>;
}

/// Production [`ProcessSpawn`] over `std::process::Command` — the adapter
/// the seam above names. Streams are piped (the spawner pumps them), and
/// `windows_hide` maps to `CREATE_NO_WINDOW` on Windows.
pub struct StdProcessSpawn;

impl ProcessSpawn for StdProcessSpawn {
    fn spawn(&self, spec: &ChildSpec) -> Result<Box<dyn ChildProcess>, String> {
        let mut command = std::process::Command::new(&spec.exec_path);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            // The upstreamproxy map reaches the child CLI process here. This is
            // legacy's inherited-passthrough leg: `subprocessEnv()` spreads the
            // map into the spawned process, and that process re-derives it from
            // its own startup. Applied BEFORE `spec.env` so an explicit entry
            // still wins, matching the spread-then-override order.
            .envs(crate::upstream_proxy::get_upstream_proxy_env())
            .envs(&spec.env)
            // The overlay omits this token, so clear the inherited value after
            // applying every explicit environment source.
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            // Assign the suspended child before its first instruction so every
            // descendant inherits the job, including processes holding the
            // stdout/stderr pipes open after the CLI itself exits.
            let job = crate::lifecycle::windows_process::JobHandle::kill_on_close()
                .map_err(|error| format!("could not create bridge child job: {error}"))?;
            let child = job
                .spawn_helper(&mut command, 0)
                .map_err(|error| format!("could not spawn bridge child in job: {error}"))?;
            return Ok(Box::new(StdChildProcess::with_job(child, job)));
        }
        #[cfg(not(windows))]
        {
            let child = command.spawn().map_err(|error| error.to_string())?;
            Ok(Box::new(StdChildProcess::new(child)))
        }
    }
}

#[cfg(windows)]
struct BridgeChildJob(crate::lifecycle::windows_process::JobHandle);

// SAFETY: a Windows job HANDLE has no thread affinity. This wrapper owns the
// handle, never duplicates/closes it manually, and all use is serialized by
// StdChildProcess::inner. Moving ownership to the wait thread is safe.
#[cfg(windows)]
unsafe impl Send for BridgeChildJob {}

struct StdChildInner {
    child: Option<std::process::Child>,
    pid: Option<u32>,
    exit: Option<ChildExit>,
    #[cfg(windows)]
    job: Option<BridgeChildJob>,
}

/// [`ChildProcess`] over a real [`std::process::Child`].
///
/// `wait()` runs on the spawner's close thread while `terminate()` may be
/// called from a handle. Keep the child behind the lock and only poll it
/// there; the short wait between polls never holds the lock, so termination
/// always retains access to the live process.
/// `terminate` and `force_terminate` both map to `kill()`: std has no
/// SIGTERM/SIGKILL distinction, which is recorded rather than papered over.
pub struct StdChildProcess {
    inner: Mutex<StdChildInner>,
}

impl StdChildProcess {
    pub fn new(child: std::process::Child) -> Self {
        let pid = child.id();
        Self {
            inner: Mutex::new(StdChildInner {
                child: Some(child),
                pid: Some(pid),
                exit: None,
                #[cfg(windows)]
                job: None,
            }),
        }
    }

    #[cfg(windows)]
    fn with_job(
        child: std::process::Child,
        job: crate::lifecycle::windows_process::JobHandle,
    ) -> Self {
        let process = Self::new(child);
        lock(&process.inner).job = Some(BridgeChildJob(job));
        process
    }
}

impl ChildProcess for StdChildProcess {
    fn pid(&self) -> Option<u32> {
        lock(&self.inner).pid
    }

    fn take_stdout(&self) -> Option<Box<dyn BufRead + Send>> {
        let mut inner = lock(&self.inner);
        inner
            .child
            .as_mut()
            .and_then(|child| child.stdout.take())
            .map(|stdout| Box::new(std::io::BufReader::new(stdout)) as Box<dyn BufRead + Send>)
    }

    fn take_stderr(&self) -> Option<Box<dyn BufRead + Send>> {
        let mut inner = lock(&self.inner);
        inner
            .child
            .as_mut()
            .and_then(|child| child.stderr.take())
            .map(|stderr| Box::new(std::io::BufReader::new(stderr)) as Box<dyn BufRead + Send>)
    }

    fn take_stdin(&self) -> Option<Box<dyn std::io::Write + Send>> {
        let mut inner = lock(&self.inner);
        inner
            .child
            .as_mut()
            .and_then(|child| child.stdin.take())
            .map(|stdin| Box::new(stdin) as Box<dyn std::io::Write + Send>)
    }

    fn terminate(&self) {
        let mut inner = lock(&self.inner);
        #[cfg(windows)]
        if let Some(job) = &inner.job {
            let _ = job.0.terminate(1);
        }
        if inner.exit.is_some() {
            return;
        }
        if let Some(child) = inner.child.as_mut() {
            let _ = child.kill();
        }
    }

    fn force_terminate(&self) {
        self.terminate();
    }

    fn wait(&self) -> ChildExit {
        loop {
            let mut inner = lock(&self.inner);
            if let Some(exit) = inner.exit.clone() {
                return exit;
            }
            let status = match inner.child.as_mut() {
                Some(child) => child.try_wait(),
                None => {
                    return ChildExit {
                        code: None,
                        signal: None,
                    };
                }
            };
            match status {
                Ok(Some(status)) => {
                    // The session owns its process tree. Reap descendants even
                    // after natural CLI exit so inherited pipes reach EOF and
                    // the spawner's stream-pump joins can finish.
                    #[cfg(windows)]
                    if let Some(job) = inner.job.take() {
                        let _ = job.0.terminate(1);
                    }
                    let exit = ChildExit {
                        code: status.code(),
                        signal: None,
                    };
                    inner.exit = Some(exit.clone());
                    return exit;
                }
                Err(_) => {
                    #[cfg(windows)]
                    if let Some(job) = inner.job.take() {
                        let _ = job.0.terminate(1);
                    }
                    let exit = ChildExit {
                        code: None,
                        signal: None,
                    };
                    inner.exit = Some(exit.clone());
                    return exit;
                }
                Ok(None) => {}
            }
            drop(inner);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

// ─── Done latch (stand-in for the `done` Promise) ───────────────────────────

/// Legacy's `done` promise resolves exactly once. Rust callers get a latch:
/// the first resolve wins and later `on_close`/`on_error` events are ignored.
pub struct DoneLatch {
    state: Mutex<Option<SessionDoneStatus>>,
    cv: Condvar,
}

impl DoneLatch {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    /// Returns true when this call resolved the latch (Promise semantics).
    pub fn resolve(&self, status: SessionDoneStatus) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(status);
            self.cv.notify_all();
            true
        } else {
            false
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn status(&self) -> Option<SessionDoneStatus> {
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn wait_timeout(&self, timeout: Duration) -> Option<SessionDoneStatus> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match self
            .cv
            .wait_timeout_while(guard, timeout, |state| state.is_none())
        {
            Ok((guard, _)) => *guard,
            Err(poisoned) => *poisoned.into_inner().0,
        }
    }
}

impl Default for DoneLatch {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Session state machine (`sessionRunner.ts:346-480`) ─────────────────────

pub type DebugFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type ActivityFn = Arc<dyn Fn(&str, &SessionActivity) + Send + Sync>;
pub type PermissionFn = Arc<dyn Fn(&str, &PermissionRequest, &str) + Send + Sync>;
pub type FirstUserMessageFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Construction inputs for [`SessionMachine`], split out so tests can build
/// one without a real spawner.
pub struct MachineConfig {
    pub session_id: String,
    /// `child.pid` as observed at spawn time; `None` renders `pid=undefined`.
    pub pid: Option<u32>,
    pub verbose: bool,
    pub access_token: String,
    pub clock: Arc<dyn Clock>,
    pub on_debug: DebugFn,
    pub on_activity: Option<ActivityFn>,
    pub on_permission_request: Option<PermissionFn>,
    pub on_first_user_message: Option<FirstUserMessageFn>,
    /// `process.stderr.write` forwarding in verbose mode.
    pub stderr_forward: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Raw NDJSON transcript sink (append mode in production).
    pub transcript: Option<Box<dyn Write + Send>>,
}

/// Event-driven core of one spawned session. Legacy wires these methods to
/// readline/child events; they are pure state transitions, which is what the
/// tests drive.
pub struct SessionMachine {
    session_id: String,
    pid: Option<u32>,
    verbose: bool,
    access_token: String,
    /// The token captured at spawn (`opts.accessToken`). Legacy passes this to
    /// permission callbacks even after `updateAccessToken` changes the handle's
    /// token (`sessionRunner.ts:425-429`).
    permission_token: String,
    activities: VecDeque<SessionActivity>,
    current_activity: Option<SessionActivity>,
    last_stderr: VecDeque<String>,
    first_user_message_seen: bool,
    clock: Arc<dyn Clock>,
    on_debug: DebugFn,
    on_activity: Option<ActivityFn>,
    on_permission_request: Option<PermissionFn>,
    on_first_user_message: Option<FirstUserMessageFn>,
    stderr_forward: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    transcript: Option<Box<dyn Write + Send>>,
    done: Arc<DoneLatch>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionMachine {
    pub fn new(config: MachineConfig, done: Arc<DoneLatch>) -> Self {
        Self {
            session_id: config.session_id,
            pid: config.pid,
            verbose: config.verbose,
            access_token: config.access_token.clone(),
            permission_token: config.access_token,
            activities: VecDeque::new(),
            current_activity: None,
            last_stderr: VecDeque::new(),
            first_user_message_seen: false,
            clock: config.clock,
            on_debug: config.on_debug,
            on_activity: config.on_activity,
            on_permission_request: config.on_permission_request,
            on_first_user_message: config.on_first_user_message,
            stderr_forward: config.stderr_forward,
            transcript: config.transcript,
            done,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn activities(&self) -> Vec<SessionActivity> {
        self.activities.iter().cloned().collect()
    }

    pub fn current_activity(&self) -> Option<SessionActivity> {
        self.current_activity.clone()
    }

    pub fn last_stderr(&self) -> Vec<String> {
        self.last_stderr.iter().cloned().collect()
    }

    pub fn first_user_message_seen(&self) -> bool {
        self.first_user_message_seen
    }

    /// `rl.on('line')` on the child's stdout (`sessionRunner.ts:371-445`).
    pub fn on_stdout_line(&mut self, line: &str) {
        // Raw NDJSON to the transcript file (`sessionRunner.ts:373-375`).
        let write_error = match self.transcript.as_mut() {
            Some(w) => {
                let mut buf = Vec::with_capacity(line.len() + 1);
                buf.extend_from_slice(line.as_bytes());
                buf.push(b'\n');
                w.write_all(&buf).err()
            }
            None => None,
        };
        if let Some(err) = write_error {
            self.transcript = None;
            let on_debug = Arc::clone(&self.on_debug);
            on_debug(&format!("[bridge:session] Transcript write error: {err}"));
        }

        // Log all messages flowing from the child CLI to the bridge.
        {
            let on_debug = Arc::clone(&self.on_debug);
            on_debug(&format!(
                "[bridge:ws] sessionId={} <<< {}",
                self.session_id,
                debug_truncate(line)
            ));
        }

        if self.verbose {
            if let Some(forward) = &self.stderr_forward {
                forward(&format!("{line}\n"));
            }
        }

        let now = self.clock.now_ms();
        let extracted = {
            let on_debug = Arc::clone(&self.on_debug);
            let session_id = self.session_id.clone();
            extract_activities(line, &session_id, now, on_debug.as_ref())
        };
        for activity in extracted {
            if self.activities.len() >= MAX_ACTIVITIES {
                self.activities.pop_front();
            }
            self.activities.push_back(activity.clone());
            self.current_activity = Some(activity.clone());
            if let Some(cb) = &self.on_activity {
                cb(&self.session_id, &activity);
            }
        }

        // Control requests and replayed user messages (`sessionRunner.ts:403-444`).
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(msg) = parsed.as_object() else {
            return;
        };
        match msg.get("type").and_then(|v| v.as_str()) {
            Some("control_request") => {
                let is_can_use_tool = msg
                    .get("request")
                    .and_then(|r| r.as_object())
                    .and_then(|r| r.get("subtype"))
                    .and_then(|v| v.as_str())
                    == Some("can_use_tool");
                if is_can_use_tool {
                    if let Some(cb) = &self.on_permission_request {
                        let request = permission_request_from_value(&parsed);
                        cb(&self.session_id, &request, &self.permission_token);
                    }
                }
                // `interrupt` is turn-level; the child handles it internally.
            }
            Some("user") => {
                if !self.first_user_message_seen {
                    if let Some(cb) = &self.on_first_user_message {
                        if let Some(text) = extract_user_message_text(&parsed) {
                            self.first_user_message_seen = true;
                            cb(&text);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// `stderrRl.on('line')` (`sessionRunner.ts:355-365`).
    pub fn on_stderr_line(&mut self, line: &str) {
        if self.verbose {
            if let Some(forward) = &self.stderr_forward {
                forward(&format!("{line}\n"));
            }
        }
        if self.last_stderr.len() >= MAX_STDERR_LINES {
            self.last_stderr.pop_front();
        }
        self.last_stderr.push_back(line.to_owned());
    }

    /// `child.on('close')` (`sessionRunner.ts:449-472`).
    pub fn on_close(&mut self, code: Option<i32>, signal: Option<String>) {
        // Close the transcript stream on exit.
        self.transcript = None;

        let status = match signal.as_deref() {
            Some("SIGTERM" | "SIGINT") => {
                let signal = signal.as_deref().unwrap_or_default();
                let on_debug = Arc::clone(&self.on_debug);
                on_debug(&format!(
                    "[bridge:session] sessionId={} interrupted signal={} pid={}",
                    self.session_id,
                    signal,
                    pid_text(self.pid)
                ));
                SessionDoneStatus::Interrupted
            }
            _ if code == Some(0) => {
                let on_debug = Arc::clone(&self.on_debug);
                on_debug(&format!(
                    "[bridge:session] sessionId={} completed exit_code=0 pid={}",
                    self.session_id,
                    pid_text(self.pid)
                ));
                SessionDoneStatus::Completed
            }
            _ => {
                let rendered = match code {
                    Some(v) => v.to_string(),
                    None => "null".to_owned(),
                };
                let on_debug = Arc::clone(&self.on_debug);
                on_debug(&format!(
                    "[bridge:session] sessionId={} failed exit_code={} pid={}",
                    self.session_id,
                    rendered,
                    pid_text(self.pid)
                ));
                SessionDoneStatus::Failed
            }
        };
        self.done.resolve(status);
    }

    /// `child.on('error')` (`sessionRunner.ts:474-479`).
    pub fn on_error(&mut self, message: &str) {
        let on_debug = Arc::clone(&self.on_debug);
        on_debug(&format!(
            "[bridge:session] sessionId={} spawn error: {}",
            self.session_id, message
        ));
        self.done.resolve(SessionDoneStatus::Failed);
    }
}

// ─── Spawner (`createSessionSpawner`, `sessionRunner.ts:248-548`) ───────────

/// Injected transcript sink. Legacy opens the file with
/// `createWriteStream(path, { flags: 'a' })`; tests record instead.
pub type TranscriptFactory =
    Arc<dyn Fn(&str) -> std::io::Result<Box<dyn Write + Send>> + Send + Sync>;

/// `SessionSpawnerDeps` (`sessionRunner.ts:45-67`) plus the two process-level
/// inputs legacy reads globally (`process.env.USER_TYPE`, `tmpdir()`).
pub struct SessionSpawnerDeps {
    pub exec_path: String,
    /// Arguments before the CLI flags (empty for compiled binaries; the
    /// script path for npm installs).
    pub script_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub verbose: bool,
    pub sandbox: bool,
    pub debug_file: Option<String>,
    pub permission_mode: Option<String>,
    /// `process.env.USER_TYPE`.
    pub user_type: Option<String>,
    /// `os.tmpdir()`; `None` uses `std::env::temp_dir()`.
    pub tmp_dir: Option<String>,
    pub on_debug: DebugFn,
    pub on_activity: Option<ActivityFn>,
    pub on_permission_request: Option<PermissionFn>,
    pub stderr_forward: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    pub transcript_factory: Option<TranscriptFactory>,
    pub clock: Arc<dyn Clock>,
}

/// Debug-file resolution (`sessionRunner.ts:250-266`).
pub fn resolve_debug_file(deps: &SessionSpawnerDeps, safe_id: &str) -> Option<String> {
    if let Some(debug_file) = &deps.debug_file {
        // `lastIndexOf('.') > 0`: a leading dot is not treated as an extension.
        match debug_file.rfind('.') {
            Some(index) if index > 0 => Some(format!(
                "{}-{}{}",
                &debug_file[..index],
                safe_id,
                &debug_file[index..]
            )),
            _ => Some(format!("{debug_file}-{safe_id}")),
        }
    } else if deps.verbose || deps.user_type.as_deref() == Some("ant") {
        let tmp = deps
            .tmp_dir
            .clone()
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
        Some(
            tmp.join("claude")
                .join(format!("bridge-session-{safe_id}.log"))
                .to_string_lossy()
                .into_owned(),
        )
    } else {
        None
    }
}

/// Transcript path (`sessionRunner.ts:270-277`): `dirname(debugFile)` +
/// `bridge-transcript-{safeId}.jsonl`.
pub fn transcript_path(debug_file: &str, safe_id: &str) -> String {
    let parent = Path::new(debug_file)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    parent
        .join(format!("bridge-transcript-{safe_id}.jsonl"))
        .to_string_lossy()
        .into_owned()
}

fn open_append(path: &str) -> std::io::Result<Box<dyn Write + Send>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    Ok(Box::new(file))
}

/// Child argv (`sessionRunner.ts:287-304`).
pub fn build_child_args(
    deps: &SessionSpawnerDeps,
    opts: &SessionSpawnOpts,
    debug_file: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = deps.script_args.clone();
    for arg in [
        "--print",
        "--sdk-url",
        opts.sdk_url.as_str(),
        "--session-id",
        opts.session_id.as_str(),
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--replay-user-messages",
    ] {
        args.push(arg.to_owned());
    }
    if deps.verbose {
        args.push("--verbose".to_owned());
    }
    if let Some(debug_file) = debug_file.filter(|s| !s.is_empty()) {
        args.push("--debug-file".to_owned());
        args.push(debug_file.to_owned());
    }
    if let Some(mode) = deps.permission_mode.as_deref().filter(|s| !s.is_empty()) {
        args.push("--permission-mode".to_owned());
        args.push(mode.to_owned());
    }
    args
}

/// Child environment (`sessionRunner.ts:306-323`).
pub fn build_child_env(
    deps: &SessionSpawnerDeps,
    opts: &SessionSpawnOpts,
) -> BTreeMap<String, String> {
    let mut env = deps.env.clone();
    // Strip the bridge's OAuth token so the child uses the session token.
    env.remove("CLAUDE_CODE_OAUTH_TOKEN");
    env.insert(
        "CLAUDE_CODE_ENVIRONMENT_KIND".to_owned(),
        "bridge".to_owned(),
    );
    if deps.sandbox {
        env.insert("CLAUDE_CODE_FORCE_SANDBOX".to_owned(), "1".to_owned());
    }
    env.insert(
        "CLAUDE_CODE_SESSION_ACCESS_TOKEN".to_owned(),
        opts.access_token.clone(),
    );
    env.insert(
        "CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2".to_owned(),
        "1".to_owned(),
    );
    if opts.use_ccr_v2 {
        env.insert("CLAUDE_CODE_USE_CCR_V2".to_owned(), "1".to_owned());
        env.insert(
            "CLAUDE_CODE_WORKER_EPOCH".to_owned(),
            opts.worker_epoch
                .map_or_else(|| "undefined".to_owned(), |epoch| epoch.to_string()),
        );
    }
    env
}

/// `SessionHandle` (`types.ts:178-190`). `done` is a promise in legacy; here
/// it is a latch with `done_status`/`wait_for_done`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionHandle: Send + Sync {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn session_id(&self) -> String;
    fn done_status(&self) -> Option<SessionDoneStatus>;
    fn wait_for_done(&self, timeout: Duration) -> Option<SessionDoneStatus>;
    fn kill(&self);
    fn force_kill(&self);
    fn activities(&self) -> Vec<SessionActivity>;
    fn current_activity(&self) -> Option<SessionActivity>;
    fn access_token(&self) -> String;
    fn last_stderr(&self) -> Vec<String>;
    fn write_stdin(&self, data: &str);
    fn update_access_token(&self, token: &str);
    /// Rust-only accessor used for debug parity (`pid=undefined`).
    fn pid(&self) -> Option<u32> {
        None
    }
}

/// `SessionSpawner` (`types.ts:209-211`).
pub trait SessionSpawner: Send + Sync {
    fn spawn(&self, opts: &SessionSpawnOpts, dir: &str) -> Result<Box<dyn SessionHandle>, String>;
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn pid_text(pid: Option<u32>) -> String {
    match pid {
        Some(pid) => pid.to_string(),
        None => "undefined".to_owned(),
    }
}

/// Reads one line without allowing an unterminated or oversized child row to
/// grow memory without bound. Returns `Some(true)` for a complete row within
/// the payload limit, `Some(false)` for an oversized row that has been drained
/// through its delimiter (or EOF), and `None` at EOF with no pending row.
/// `line` contains bytes only for accepted rows. One extra byte is temporarily
/// retained so a CR immediately before LF does not count against the payload.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<bool>> {
    line.clear();
    let mut oversized = false;
    let mut read_any = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !read_any {
                return Ok(None);
            }
            if !oversized && line.len() > MAX_SESSION_ROW_BYTES {
                oversized = true;
                line.clear();
            }
            return Ok(Some(!oversized));
        }

        let newline_at = available.iter().position(|byte| *byte == b'\n');
        let payload_len = newline_at.unwrap_or(available.len());
        let consumed = payload_len + usize::from(newline_at.is_some());
        read_any = true;

        if !oversized {
            let storage_limit = MAX_SESSION_ROW_BYTES + 1;
            let remaining = storage_limit.saturating_sub(line.len());
            let copied = payload_len.min(remaining);
            line.extend_from_slice(&available[..copied]);
            if copied < payload_len {
                oversized = true;
                line.clear();
            }
        }

        reader.consume(consumed);

        if newline_at.is_some() {
            if !oversized && line.last() == Some(&b'\r') {
                line.pop();
            }
            if !oversized && line.len() > MAX_SESSION_ROW_BYTES {
                oversized = true;
                line.clear();
            }
            return Ok(Some(!oversized));
        }
    }
}

fn report_pump_row_error(machine: &Arc<Mutex<SessionMachine>>, is_stdout: bool, message: &str) {
    let mut guard = lock(machine);
    if is_stdout {
        let on_debug = Arc::clone(&guard.on_debug);
        on_debug(&format!("[bridge:session] {message}"));
    } else {
        // Keep an explicit bounded diagnostic in the stderr history rather
        // than retaining any prefix of an invalid/oversized row as real data.
        guard.on_stderr_line(message);
    }
}

fn pump_lines<R: BufRead>(mut reader: R, machine: Arc<Mutex<SessionMachine>>, is_stdout: bool) {
    let mut line = Vec::with_capacity(8192);
    loop {
        match read_bounded_line(&mut reader, &mut line) {
            Ok(None) | Err(_) => break,
            Ok(Some(false)) => {
                let stream = if is_stdout { "stdout" } else { "stderr" };
                report_pump_row_error(
                    &machine,
                    is_stdout,
                    &format!("{stream} row exceeded {MAX_SESSION_ROW_BYTES}-byte limit; skipped"),
                );
            }
            Ok(Some(true)) => match std::str::from_utf8(&line) {
                Ok(line) => {
                    let mut guard = lock(&machine);
                    if is_stdout {
                        guard.on_stdout_line(line);
                    } else {
                        guard.on_stderr_line(line);
                    }
                }
                Err(_) => {
                    let stream = if is_stdout { "stdout" } else { "stderr" };
                    report_pump_row_error(
                        &machine,
                        is_stdout,
                        &format!("{stream} row contained invalid UTF-8; skipped"),
                    );
                }
            },
        }
    }
}

/// Production spawner: builds argv/env, spawns through the [`ProcessSpawn`]
/// seam, pumps stdout/stderr into a [`SessionMachine`], and resolves `done`
/// after both pumps drain.
pub struct SessionRunnerSpawner<P: ProcessSpawn> {
    deps: Arc<SessionSpawnerDeps>,
    process: P,
}

impl<P: ProcessSpawn> SessionRunnerSpawner<P> {
    pub fn new(deps: Arc<SessionSpawnerDeps>, process: P) -> Self {
        Self { deps, process }
    }
}

/// Handle for a spawn failure. Legacy's `spawn()` still returns a handle whose
/// `done` resolves `failed` from the `'error'` event.
struct DegradedSessionHandle {
    session_id: String,
    done: Arc<DoneLatch>,
    access_token: Mutex<String>,
    on_debug: DebugFn,
}

impl SessionHandle for DegradedSessionHandle {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn done_status(&self) -> Option<SessionDoneStatus> {
        self.done.status()
    }

    fn wait_for_done(&self, timeout: Duration) -> Option<SessionDoneStatus> {
        self.done.wait_timeout(timeout)
    }

    fn kill(&self) {}

    fn force_kill(&self) {}

    fn activities(&self) -> Vec<SessionActivity> {
        Vec::new()
    }

    fn current_activity(&self) -> Option<SessionActivity> {
        None
    }

    fn access_token(&self) -> String {
        lock(&self.access_token).clone()
    }

    fn last_stderr(&self) -> Vec<String> {
        Vec::new()
    }

    fn write_stdin(&self, _data: &str) {
        // No child stdin exists after a spawn error.
    }

    fn update_access_token(&self, token: &str) {
        *lock(&self.access_token) = token.to_owned();
        // `updateAccessToken` logs this even when there is no stdin to write to.
        (self.on_debug)(&format!(
            "[bridge:session] Sent token refresh via stdin for sessionId={}",
            self.session_id
        ));
    }
}

/// Live session handle. All accessors lock the shared [`SessionMachine`].
pub struct RunnerSessionHandle {
    session_id: String,
    done: Arc<DoneLatch>,
    machine: Arc<Mutex<SessionMachine>>,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    child: Option<Arc<dyn ChildProcess>>,
    stdin: Mutex<Option<Box<dyn Write + Send>>>,
    kill_sent: AtomicBool,
    force_kill_sent: AtomicBool,
    on_debug: DebugFn,
}

impl RunnerSessionHandle {
    fn write_stdin_locked(&self, data: &str) {
        let mut guard = lock(&self.stdin);
        let Some(writer) = guard.as_mut() else {
            return;
        };
        let on_debug = Arc::clone(&self.on_debug);
        on_debug(&format!(
            "[bridge:ws] sessionId={} >>> {}",
            self.session_id,
            debug_truncate(data)
        ));
        if let Err(err) = writer.write_all(data.as_bytes()) {
            // Rust-only diagnostic: legacy surfaces this asynchronously on the
            // stream 'error' event, which this port has no event for.
            on_debug(&format!("[bridge:session] stdin write error: {err}"));
            *guard = None;
        }
    }
}

impl SessionHandle for RunnerSessionHandle {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn done_status(&self) -> Option<SessionDoneStatus> {
        self.done.status()
    }

    fn wait_for_done(&self, timeout: Duration) -> Option<SessionDoneStatus> {
        self.done.wait_timeout(timeout)
    }

    fn kill(&self) {
        // Node's `child.killed` is set by `child.kill()` with any signal, so a
        // force-kill makes a later SIGTERM call a no-op (`sessionRunner.ts:492`).
        if !self.force_kill_sent.load(Ordering::SeqCst)
            && !self.kill_sent.swap(true, Ordering::SeqCst)
        {
            let pid = self.pid();
            let on_debug = Arc::clone(&self.on_debug);
            on_debug(&format!(
                "[bridge:session] Sending SIGTERM to sessionId={} pid={}",
                self.session_id,
                pid_text(pid)
            ));
            if let Some(child) = &self.child {
                child.terminate();
            }
        }
    }

    fn force_kill(&self) {
        if !self.force_kill_sent.load(Ordering::SeqCst) {
            let pid = self.pid();
            // Legacy: `if (!sigkillSent && child.pid)`. A missing pid means the
            // flag is not set, so a later call can still force-kill.
            if pid.is_some() {
                self.force_kill_sent.store(true, Ordering::SeqCst);
                let on_debug = Arc::clone(&self.on_debug);
                on_debug(&format!(
                    "[bridge:session] Sending SIGKILL to sessionId={} pid={}",
                    self.session_id,
                    pid_text(pid)
                ));
                if let Some(child) = &self.child {
                    child.force_terminate();
                }
            }
        }
    }

    fn activities(&self) -> Vec<SessionActivity> {
        lock(&self.machine).activities()
    }

    fn current_activity(&self) -> Option<SessionActivity> {
        lock(&self.machine).current_activity()
    }

    fn access_token(&self) -> String {
        lock(&self.machine).access_token().to_owned()
    }

    fn last_stderr(&self) -> Vec<String> {
        lock(&self.machine).last_stderr()
    }

    fn write_stdin(&self, data: &str) {
        self.write_stdin_locked(data);
    }

    fn update_access_token(&self, token: &str) {
        {
            let mut machine = lock(&self.machine);
            // Rust has no private field mutation on the machine from outside;
            // the machine owns the token it exposes to permission callbacks.
            machine.set_access_token(token);
        }
        let payload = serde_json::json!({
            "type": "update_environment_variables",
            "variables": { "CLAUDE_CODE_SESSION_ACCESS_TOKEN": token },
        });
        let line = serde_json::to_string(&payload)
            .expect("serializing a string-only token payload cannot fail");
        self.write_stdin_locked(&format!("{line}\n"));
        let on_debug = Arc::clone(&self.on_debug);
        on_debug(&format!(
            "[bridge:session] Sent token refresh via stdin for sessionId={}",
            self.session_id
        ));
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.pid())
    }
}

impl SessionMachine {
    /// `updateAccessToken` updates the token the permission callback sees
    /// (`sessionRunner.ts:527-528` mutates `handle.accessToken`).
    pub fn set_access_token(&mut self, token: &str) {
        self.access_token = token.to_owned();
    }
}

impl<P: ProcessSpawn + 'static> SessionSpawner for SessionRunnerSpawner<P> {
    fn spawn(&self, opts: &SessionSpawnOpts, dir: &str) -> Result<Box<dyn SessionHandle>, String> {
        let deps = &self.deps;
        let safe_id = safe_filename_id(&opts.session_id);
        let debug_file = resolve_debug_file(deps, &safe_id);

        let transcript = if let Some(configured_debug_file) = &deps.debug_file {
            let path = transcript_path(configured_debug_file, &safe_id);
            let opened = match &deps.transcript_factory {
                Some(factory) => factory(&path),
                None => open_append(&path),
            };
            let stream = match opened {
                Ok(stream) => Some(stream),
                Err(err) => {
                    (deps.on_debug)(&format!("[bridge:session] Transcript write error: {err}"));
                    None
                }
            };
            (deps.on_debug)(&format!("[bridge:session] Transcript log: {path}"));
            stream
        } else {
            None
        };

        let args = build_child_args(deps, opts, debug_file.as_deref());
        let env = build_child_env(deps, opts);

        (deps.on_debug)(&format!(
            "[bridge:session] Spawning sessionId={} sdkUrl={} accessToken={}",
            opts.session_id,
            opts.sdk_url,
            if opts.access_token.is_empty() {
                "MISSING"
            } else {
                "present"
            }
        ));
        (deps.on_debug)(&format!("[bridge:session] Child args: {}", args.join(" ")));
        if let Some(debug_file) = &debug_file {
            (deps.on_debug)(&format!("[bridge:session] Debug log: {debug_file}"));
        }

        let spec = ChildSpec {
            exec_path: deps.exec_path.clone(),
            args,
            cwd: dir.to_owned(),
            env,
            windows_hide: true,
        };
        let child = match self.process.spawn(&spec) {
            Ok(child) => child,
            Err(err) => {
                (deps.on_debug)(&format!(
                    "[bridge:session] sessionId={} spawn error: {}",
                    opts.session_id, err
                ));
                let done = Arc::new(DoneLatch::new());
                done.resolve(SessionDoneStatus::Failed);
                return Ok(Box::new(DegradedSessionHandle {
                    session_id: opts.session_id.clone(),
                    done,
                    access_token: Mutex::new(opts.access_token.clone()),
                    on_debug: Arc::clone(&deps.on_debug),
                }));
            }
        };

        (deps.on_debug)(&format!(
            "[bridge:session] sessionId={} pid={}",
            opts.session_id,
            pid_text(child.pid())
        ));

        let stdin = child.take_stdin();
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        let done = Arc::new(DoneLatch::new());
        let machine = Arc::new(Mutex::new(SessionMachine::new(
            MachineConfig {
                session_id: opts.session_id.clone(),
                pid: child.pid(),
                verbose: deps.verbose,
                access_token: opts.access_token.clone(),
                clock: Arc::clone(&deps.clock),
                on_debug: Arc::clone(&deps.on_debug),
                on_activity: deps.on_activity.clone(),
                on_permission_request: deps.on_permission_request.clone(),
                on_first_user_message: opts.on_first_user_message.clone(),
                stderr_forward: deps.stderr_forward.clone(),
                transcript,
            },
            Arc::clone(&done),
        )));

        let stdout_join = stdout.map(|reader| {
            let machine = Arc::clone(&machine);
            std::thread::spawn(move || pump_lines(reader, machine, true))
        });
        let stderr_join = stderr.map(|reader| {
            let machine = Arc::clone(&machine);
            std::thread::spawn(move || pump_lines(reader, machine, false))
        });

        let child: Arc<dyn ChildProcess> = Arc::from(child);
        let close_child = Arc::clone(&child);
        let close_machine = Arc::clone(&machine);
        std::thread::spawn(move || {
            let exit = close_child.wait();
            if let Some(join) = stdout_join {
                let _ = join.join();
            }
            if let Some(join) = stderr_join {
                let _ = join.join();
            }
            let mut machine = lock(&close_machine);
            machine.on_close(exit.code, exit.signal);
        });

        Ok(Box::new(RunnerSessionHandle {
            session_id: opts.session_id.clone(),
            done,
            machine,
            child: Some(child),
            stdin: Mutex::new(stdin),
            kill_sent: AtomicBool::new(false),
            force_kill_sent: AtomicBool::new(false),
            on_debug: Arc::clone(&deps.on_debug),
        }))
    }
}

// ─── `createSession.ts` ─────────────────────────────────────────────────────
//
// The four functions below are synchronous ports of legacy's `async` bodies.
// Network I/O is behind [`HttpClient`]; auth/org/model/branch lookups are
// closures so tests never touch real credentials. Archive is the only function
// that throws on failure, matching legacy's deliberate lack of a try/catch.

/// `getOauthConfig().BASE_API_URL` (`src/constants/oauth.ts:85`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_BASE_API_URL: &str = "https://api.anthropic.com";
/// Beta header used by all four `createSession.ts` requests.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CCR_BYOC_BETA: &str = "ccr-byoc-2025-07-29";
/// `timeout: 10_000` in `getBridgeSession`/`archiveBridgeSession`/
/// `updateBridgeSessionTitle`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_HTTP_TIMEOUT_MS: u64 = 10_000;

/// `SessionEvent` (`createSession.ts:20-23`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
}

/// `GitSource` (`createSession.ts:7-11`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// `GitOutcome` (`createSession.ts:13-16`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitOutcome {
    #[serde(rename = "type")]
    pub kind: String,
    pub git_info: GitInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GitInfo {
    #[serde(rename = "type")]
    pub kind: String,
    pub repo: String,
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionContext {
    pub sources: Vec<GitSource>,
    pub outcomes: Vec<GitOutcome>,
    pub model: String,
}

/// `requestBody` (`createSession.ts:125-136`). Field order is the declaration
/// order so `serde_json` reproduces legacy's `JSON.stringify` key order.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CreateSessionRequestBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub events: Vec<SessionEvent>,
    pub session_context: SessionContext,
    pub environment_id: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// Arguments of `createBridgeSession` (`createSession.ts:34-54`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CreateBridgeSessionArgs {
    pub environment_id: String,
    pub title: Option<String>,
    pub events: Vec<SessionEvent>,
    pub git_repo_url: Option<String>,
    pub branch: String,
    /// `AbortSignal` stand-in; the client adapter honours it.
    pub signal: Option<Arc<AtomicBool>>,
    pub base_url: Option<String>,
    pub get_access_token: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    pub permission_mode: Option<String>,
}

/// Per-call options of `getBridgeSession`/`archiveBridgeSession`/
/// `updateBridgeSessionTitle`.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeSessionRequestOpts {
    pub base_url: Option<String>,
    pub get_access_token: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    /// `archiveBridgeSession`'s `timeoutMs`.
    pub timeout_ms: Option<u64>,
}

/// One HTTP exchange, already serialized. The client must return `Ok` for any
/// received response (4xx/5xx included) and `Err` only for transport failure
/// or abort, so the port can apply axios's `validateStatus: s => s < 500`.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
    pub abort_signal: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// `errorMessage(err)` (`src/utils/errors.ts:119-121`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HttpError {
    pub message: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait HttpClient: Send + Sync {
    fn request(&self, request: HttpRequest) -> Result<HttpResponse, HttpError>;
}

/// Maximum response body bytes read by [`ReqwestHttpClient`].
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Default request timeout for [`ReqwestHttpClient`] when [`HttpRequest::timeout_ms`] is unset.
const DEFAULT_REQWEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Production [`HttpClient`] over reqwest (blocking). Any received response
/// (4xx/5xx included) is `Ok`; only transport failure, an exceeded response
/// body cap, or a set abort signal is `Err`, matching the trait contract. The
/// abort signal is checked before the request; a reqwest timeout bounds the
/// wait itself (legacy's axios abort cannot be ported onto a blocking call
/// without a helper thread, and the timeout is the documented bound).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ReqwestHttpClient {
    client: reqwest::blocking::Client,
    max_response_bytes: usize,
}

impl ReqwestHttpClient {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::with_max_response_bytes(MAX_HTTP_RESPONSE_BYTES)
    }

    fn with_max_response_bytes(max_response_bytes: usize) -> Self {
        let client = reqwest::blocking::Client::builder()
            // Bridge session requests carry OAuth bearer tokens; never follow
            // redirects that could replay credentials to another origin.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(DEFAULT_REQWEST_TIMEOUT)
            .build()
            .expect("reqwest blocking client builder with static config should succeed");
        Self {
            client,
            max_response_bytes,
        }
    }
}

impl Default for ReqwestHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient for ReqwestHttpClient {
    fn request(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        use std::io::Read as _;

        if request
            .abort_signal
            .as_ref()
            .is_some_and(|signal| signal.load(Ordering::SeqCst))
        {
            return Err(HttpError {
                message: "canceled".to_owned(),
            });
        }
        let method =
            reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|error| HttpError {
                message: format!("invalid method: {error}"),
            })?;
        let timeout = request
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_REQWEST_TIMEOUT);
        let mut builder = self.client.request(method, &request.url).timeout(timeout);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if let Some(body) = &request.body {
            builder = builder.body(body.clone());
        }
        let response = builder.send().map_err(|error| HttpError {
            message: error.to_string(),
        })?;
        let status = response.status().as_u16();
        let limit = self.max_response_bytes;
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(HttpError {
                message: format!("response body exceeds {limit} bytes"),
            });
        }
        let mut bytes = Vec::new();
        response
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| HttpError {
                message: error.to_string(),
            })?;
        if bytes.len() > limit {
            return Err(HttpError {
                message: format!("response body exceeds {limit} bytes"),
            });
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        Ok(HttpResponse { status, body })
    }
}

/// Auth/org/model/branch/git lookups used by `createSession.ts`. All are
/// closures so the module stays offline and deterministic under test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeSessionApiDeps {
    pub client: Arc<dyn HttpClient>,
    /// `getClaudeAIOAuthTokens()?.accessToken`.
    pub access_token: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// `await getOrganizationUUID()`.
    pub organization_uuid: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// `getOauthConfig().BASE_API_URL`.
    pub base_api_url: String,
    /// `await getDefaultBranch()`.
    pub default_branch: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// `getMainLoopModel()`.
    pub main_loop_model: Arc<dyn Fn() -> String + Send + Sync>,
    /// `isCseShimEnabled()`; `true` is the legacy default when no gate is
    /// registered. Used by `toCompatSessionId` in `updateBridgeSessionTitle`.
    pub cse_shim_enabled: bool,
    pub on_debug: DebugFn,
}

/// `getBridgeSession`'s response shape (`createSession.ts:192-193`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeSessionInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

// ── `sessionIdCompat.ts` helpers used by `updateBridgeSessionTitle` ─────────

/// `toCompatSessionId` (`src/bridge/sessionIdCompat.ts:38-42`). The global
/// `setCseShimGate` is replaced by the explicit `shim_enabled` flag.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compat_session_id(id: &str, shim_enabled: bool) -> String {
    if !id.starts_with("cse_") {
        return id.to_owned();
    }
    if !shim_enabled {
        return id.to_owned();
    }
    format!("session_{}", &id["cse_".len()..])
}

/// `toInfraSessionId` (`src/bridge/sessionIdCompat.ts:54-57`). Not used by
/// `createSession.ts`; ported alongside its sibling for the reconnect path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_infra_session_id(id: &str) -> String {
    if !id.starts_with("session_") {
        return id.to_owned();
    }
    format!("cse_{}", &id["session_".len()..])
}

// ── Repository parsing (`src/utils/detectRepository.ts:87-176`) ─────────────

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ParsedRepository {
    pub host: String,
    pub owner: String,
    pub name: String,
}

/// `looksLikeRealHostname` (`detectRepository.ts:170-176`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn looks_like_real_hostname(host: &str) -> bool {
    if !host.contains('.') {
        return false;
    }
    let Some(last) = host.rsplit('.').next() else {
        return false;
    };
    !last.is_empty() && last.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Strip one trailing `.git` the way `(?:\.git)?$` does. The bare string
/// `.git` is not stripped (the name group needs at least one character).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn strip_git_suffix(name: &str) -> &str {
    if name.len() > 4 {
        if let Some(stem) = name.strip_suffix(".git") {
            return stem;
        }
    }
    name
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn split_url_parts(rest: &str) -> Option<(&str, &str, &str)> {
    // `[^/:]+(?::\d+)?` host, then `/owner/name`.
    let (host_with_port, remainder) = rest.split_once('/')?;
    let (owner, name) = remainder.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    if host_with_port.is_empty() {
        return None;
    }
    if let Some((host, port)) = host_with_port.split_once(':') {
        if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    } else if host_with_port.contains(':') {
        return None;
    }
    Some((host_with_port, owner, name))
}

/// `parseGitRemote` (`detectRepository.ts:87-124`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_git_remote(input: &str) -> Option<ParsedRepository> {
    let trimmed = input.trim();

    // SSH form: `git@host:owner/repo.git`
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some((host, path)) = rest.split_once(':') {
            if let Some((owner, name)) = path.split_once('/') {
                if !host.is_empty()
                    && !owner.is_empty()
                    && !name.is_empty()
                    && !name.contains('/')
                    && looks_like_real_hostname(host)
                {
                    return Some(ParsedRepository {
                        host: host.to_owned(),
                        owner: owner.to_owned(),
                        name: strip_git_suffix(name).to_owned(),
                    });
                }
            }
        }
        return None;
    }

    // URL form: `scheme://[user@]host[:port]/owner/repo[.git]`
    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(scheme, "http" | "https" | "ssh" | "git") {
        return None;
    }
    // Optional userinfo: `(?:[^@]+@)?`. Legacy's greedy `[^@]+@` consumes up
    // to the last `@` before the host; for repository URLs that is the
    // userinfo separator.
    let rest = match rest.rfind('@') {
        Some(index) => &rest[index + 1..],
        None => rest,
    };
    let (host_with_port, owner, name) = split_url_parts(rest)?;
    let host_without_port = host_with_port.split(':').next().unwrap_or("");
    if !looks_like_real_hostname(host_without_port) {
        return None;
    }
    let host = if scheme == "https" || scheme == "http" {
        host_with_port
    } else {
        host_without_port
    };
    Some(ParsedRepository {
        host: host.to_owned(),
        owner: owner.to_owned(),
        name: strip_git_suffix(name).to_owned(),
    })
}

/// `parseGitHubRepository` (`detectRepository.ts:132-161`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_github_repository(input: &str, on_debug: &dyn Fn(&str)) -> Option<String> {
    let trimmed = input.trim();

    if let Some(parsed) = parse_git_remote(trimmed) {
        // Callers assume github.com; GHE hosts use parseGitRemote directly.
        if parsed.host != "github.com" {
            return None;
        }
        return Some(format!("{}/{}", parsed.owner, parsed.name));
    }

    if !trimmed.contains("://") && !trimmed.contains('@') && trimmed.contains('/') {
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
            return Some(format!("{}/{}", parts[0], strip_git_suffix(parts[1])));
        }
    }

    on_debug(&format!("Could not parse repository from: {trimmed}"));
    None
}

// ── Shared request helpers ─────────────────────────────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn resolve_call_token(
    get_access_token: Option<&Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    deps: &BridgeSessionApiDeps,
) -> Option<String> {
    // `getAccessToken?.() ?? getClaudeAIOAuthTokens()?.accessToken`: a missing
    // callback OR a callback returning undefined both fall back.
    match get_access_token {
        Some(getter) => getter().or_else(|| (deps.access_token)()),
        None => (deps.access_token)(),
    }
    .filter(|token| !token.is_empty())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn oauth_headers(access_token: &str) -> BTreeMap<String, String> {
    // `getOAuthHeaders` (`src/utils/teleport/api.ts:276-282`). A BTreeMap
    // sorts keys; HTTP header order is not observable.
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {access_token}"));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    headers.insert("anthropic-version".to_owned(), "2023-06-01".to_owned());
    headers
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ccr_headers(access_token: &str, organization_uuid: &str) -> BTreeMap<String, String> {
    let mut headers = oauth_headers(access_token);
    headers.insert("anthropic-beta".to_owned(), CCR_BYOC_BETA.to_owned());
    headers.insert(
        "x-organization-uuid".to_owned(),
        organization_uuid.to_owned(),
    );
    headers
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn axios_status_message(status: u16) -> String {
    format!("Request failed with status code {status}")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_json_body(body: &str) -> Option<Value> {
    serde_json::from_str(body).ok()
}

/// `extractErrorDetail` (`src/bridge/debugUtils.ts:106-121`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn extract_error_detail(data: Option<&Value>) -> Option<String> {
    let object = data?.as_object()?;
    if let Some(Value::String(message)) = object.get("message") {
        return Some(message.clone());
    }
    if let Some(Value::Object(error)) = object.get("error") {
        if let Some(Value::String(message)) = error.get("message") {
            return Some(message.clone());
        }
    }
    None
}

/// `status${detail ? `: ${detail}` : ''}` (`createSession.ts:163`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn status_with_detail(prefix: &str, status: u16, detail: Option<&String>) -> String {
    match detail.filter(|d| !d.is_empty()) {
        Some(detail) => format!("{prefix} {status}: {detail}"),
        None => format!("{prefix} {status}"),
    }
}

/// `branch || (await getDefaultBranch()) || undefined` (`createSession.ts:86`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn revision_for(deps: &BridgeSessionApiDeps, branch: &str) -> Option<String> {
    if !branch.is_empty() {
        return Some(branch.to_owned());
    }
    (deps.default_branch)().filter(|branch| !branch.is_empty())
}

/// `` `claude/${branch || 'task'}` `` (`createSession.ts:97`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn branch_label(branch: &str) -> String {
    if branch.is_empty() {
        "claude/task".to_owned()
    } else {
        format!("claude/{branch}")
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn git_context(
    deps: &BridgeSessionApiDeps,
    args: &CreateBridgeSessionArgs,
) -> (Option<GitSource>, Option<GitOutcome>) {
    // `if (gitRepoUrl)` — the empty string is falsy.
    let Some(git_repo_url) = args.git_repo_url.as_deref().filter(|url| !url.is_empty()) else {
        return (None, None);
    };

    if let Some(parsed) = parse_git_remote(git_repo_url) {
        let revision = revision_for(deps, &args.branch);
        let source = GitSource {
            kind: "git_repository".to_owned(),
            url: format!("https://{}/{}/{}", parsed.host, parsed.owner, parsed.name),
            revision,
        };
        let outcome = GitOutcome {
            kind: "git_repository".to_owned(),
            git_info: GitInfo {
                kind: "github".to_owned(),
                repo: format!("{}/{}", parsed.owner, parsed.name),
                branches: vec![branch_label(&args.branch)],
            },
        };
        return (Some(source), Some(outcome));
    }

    let Some(owner_repo) = parse_github_repository(git_repo_url, deps.on_debug.as_ref()) else {
        return (None, None);
    };
    let mut parts = owner_repo.splitn(2, '/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty() || name.is_empty() {
        return (None, None);
    }
    let revision = revision_for(deps, &args.branch);
    let source = GitSource {
        kind: "git_repository".to_owned(),
        url: format!("https://github.com/{owner}/{name}"),
        revision,
    };
    let outcome = GitOutcome {
        kind: "git_repository".to_owned(),
        git_info: GitInfo {
            kind: "github".to_owned(),
            repo: format!("{owner}/{name}"),
            branches: vec![branch_label(&args.branch)],
        },
    };
    (Some(source), Some(outcome))
}

// ── `createBridgeSession` (`createSession.ts:34-180`) ──────────────────────

/// Returns the new session ID, or `None` when creation fails (non-fatal).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_bridge_session(
    deps: &BridgeSessionApiDeps,
    args: &CreateBridgeSessionArgs,
) -> Option<String> {
    let access_token = resolve_call_token(args.get_access_token.as_ref(), deps);
    let Some(access_token) = access_token else {
        (deps.on_debug)("[bridge] No access token for session creation");
        return None;
    };

    let org_uuid = (deps.organization_uuid)().filter(|uuid| !uuid.is_empty());
    let Some(org_uuid) = org_uuid else {
        (deps.on_debug)("[bridge] No org UUID for session creation");
        return None;
    };

    let (git_source, git_outcome) = git_context(deps, args);

    let request_body = CreateSessionRequestBody {
        title: args.title.clone(),
        events: args.events.clone(),
        session_context: SessionContext {
            sources: git_source.into_iter().collect(),
            outcomes: git_outcome.into_iter().collect(),
            model: (deps.main_loop_model)(),
        },
        environment_id: args.environment_id.clone(),
        source: "remote-control".to_owned(),
        permission_mode: args
            .permission_mode
            .as_deref()
            .filter(|mode| !mode.is_empty())
            .map(str::to_owned),
    };
    let body = serde_json::to_string(&request_body)
        .expect("CreateSessionRequestBody contains only serializable fields");

    let headers = ccr_headers(&access_token, &org_uuid);
    let base_url = args.base_url.as_deref().unwrap_or(&deps.base_api_url);
    let url = format!("{base_url}/v1/sessions");

    let response = match (deps.client).request(HttpRequest {
        method: "POST".to_owned(),
        url,
        headers,
        body: Some(body),
        timeout_ms: None,
        abort_signal: args.signal.clone(),
    }) {
        Ok(response) => response,
        Err(error) => {
            (deps.on_debug)(&format!(
                "[bridge] Session creation request failed: {}",
                error.message
            ));
            return None;
        }
    };

    let response = match response.status {
        status if status >= 500 => {
            (deps.on_debug)(&format!(
                "[bridge] Session creation request failed: {}",
                axios_status_message(status)
            ));
            return None;
        }
        _ => response,
    };

    let parsed = parse_json_body(&response.body);
    let is_success = response.status == 200 || response.status == 201;
    if !is_success {
        let detail = extract_error_detail(parsed.as_ref());
        (deps.on_debug)(&status_with_detail(
            "[bridge] Session creation failed with status",
            response.status,
            detail.as_ref(),
        ));
        return None;
    }

    match parsed.as_ref().and_then(|value| value.as_object()) {
        Some(object) => match object.get("id") {
            Some(Value::String(id)) => Some(id.clone()),
            _ => {
                (deps.on_debug)("[bridge] No session ID in response");
                None
            }
        },
        None => {
            (deps.on_debug)("[bridge] No session ID in response");
            None
        }
    }
}

// ── `getBridgeSession` (`createSession.ts:190-244`) ────────────────────────

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_bridge_session(
    session_id: &str,
    deps: &BridgeSessionApiDeps,
    opts: &BridgeSessionRequestOpts,
) -> Option<BridgeSessionInfo> {
    let access_token = resolve_call_token(opts.get_access_token.as_ref(), deps);
    let Some(access_token) = access_token else {
        (deps.on_debug)("[bridge] No access token for session fetch");
        return None;
    };

    let org_uuid = (deps.organization_uuid)().filter(|uuid| !uuid.is_empty());
    let Some(org_uuid) = org_uuid else {
        (deps.on_debug)("[bridge] No org UUID for session fetch");
        return None;
    };

    let headers = ccr_headers(&access_token, &org_uuid);
    let base_url = opts.base_url.as_deref().unwrap_or(&deps.base_api_url);
    let url = format!("{base_url}/v1/sessions/{session_id}");
    (deps.on_debug)(&format!("[bridge] Fetching session {session_id}"));

    let response = match (deps.client).request(HttpRequest {
        method: "GET".to_owned(),
        url,
        headers,
        body: None,
        timeout_ms: Some(DEFAULT_HTTP_TIMEOUT_MS),
        abort_signal: None,
    }) {
        Ok(response) => response,
        Err(error) => {
            (deps.on_debug)(&format!(
                "[bridge] Session fetch request failed: {}",
                error.message
            ));
            return None;
        }
    };

    if response.status >= 500 {
        (deps.on_debug)(&format!(
            "[bridge] Session fetch request failed: {}",
            axios_status_message(response.status)
        ));
        return None;
    }

    let parsed = parse_json_body(&response.body);
    if response.status != 200 {
        let detail = extract_error_detail(parsed.as_ref());
        (deps.on_debug)(&status_with_detail(
            "[bridge] Session fetch failed with status",
            response.status,
            detail.as_ref(),
        ));
        return None;
    }

    match parsed {
        Some(value @ Value::Object(_)) => serde_json::from_value(value).ok(),
        _ => None,
    }
}

// ── `archiveBridgeSession` (`createSession.ts:263-317`) ────────────────────

/// Best-effort archival semantics, but a transport/5xx failure is returned as
/// an error exactly as legacy throws (call sites `.catch()` it).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn archive_bridge_session(
    session_id: &str,
    deps: &BridgeSessionApiDeps,
    opts: &BridgeSessionRequestOpts,
) -> Result<(), HttpError> {
    let access_token = resolve_call_token(opts.get_access_token.as_ref(), deps);
    let Some(access_token) = access_token else {
        (deps.on_debug)("[bridge] No access token for session archive");
        return Ok(());
    };

    let org_uuid = (deps.organization_uuid)().filter(|uuid| !uuid.is_empty());
    let Some(org_uuid) = org_uuid else {
        (deps.on_debug)("[bridge] No org UUID for session archive");
        return Ok(());
    };

    let headers = ccr_headers(&access_token, &org_uuid);
    let base_url = opts.base_url.as_deref().unwrap_or(&deps.base_api_url);
    let url = format!("{base_url}/v1/sessions/{session_id}/archive");
    (deps.on_debug)(&format!("[bridge] Archiving session {session_id}"));

    let response = (deps.client).request(HttpRequest {
        method: "POST".to_owned(),
        url,
        headers,
        body: Some("{}".to_owned()),
        timeout_ms: Some(opts.timeout_ms.unwrap_or(DEFAULT_HTTP_TIMEOUT_MS)),
        abort_signal: None,
    })?;

    if response.status >= 500 {
        return Err(HttpError {
            message: axios_status_message(response.status),
        });
    }

    if response.status == 200 {
        (deps.on_debug)(&format!(
            "[bridge] Session {session_id} archived successfully"
        ));
    } else {
        let parsed = parse_json_body(&response.body);
        let detail = extract_error_detail(parsed.as_ref());
        (deps.on_debug)(&status_with_detail(
            "[bridge] Session archive failed with status",
            response.status,
            detail.as_ref(),
        ));
    }
    Ok(())
}

// ── `updateBridgeSessionTitle` (`createSession.ts:327-384`) ────────────────

/// Best-effort title sync; every failure is swallowed into debug output,
/// exactly like legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn update_bridge_session_title(
    session_id: &str,
    title: &str,
    deps: &BridgeSessionApiDeps,
    opts: &BridgeSessionRequestOpts,
) {
    let access_token = resolve_call_token(opts.get_access_token.as_ref(), deps);
    let Some(access_token) = access_token else {
        (deps.on_debug)("[bridge] No access token for session title update");
        return;
    };

    let org_uuid = (deps.organization_uuid)().filter(|uuid| !uuid.is_empty());
    let Some(org_uuid) = org_uuid else {
        (deps.on_debug)("[bridge] No org UUID for session title update");
        return;
    };

    let headers = ccr_headers(&access_token, &org_uuid);
    // Compat gateway only accepts `session_*` (`compat/convert.go:27`).
    let compat_id = to_compat_session_id(session_id, deps.cse_shim_enabled);
    let base_url = opts.base_url.as_deref().unwrap_or(&deps.base_api_url);
    let url = format!("{base_url}/v1/sessions/{compat_id}");
    (deps.on_debug)(&format!(
        "[bridge] Updating session title: {compat_id} → {title}"
    ));

    let body = serde_json::to_string(&TitleBody { title })
        .expect("TitleBody contains only serializable fields");

    let response = match (deps.client).request(HttpRequest {
        method: "PATCH".to_owned(),
        url,
        headers,
        body: Some(body),
        timeout_ms: Some(DEFAULT_HTTP_TIMEOUT_MS),
        abort_signal: None,
    }) {
        Ok(response) => response,
        Err(error) => {
            (deps.on_debug)(&format!(
                "[bridge] Session title update request failed: {}",
                error.message
            ));
            return;
        }
    };

    if response.status >= 500 {
        (deps.on_debug)(&format!(
            "[bridge] Session title update request failed: {}",
            axios_status_message(response.status)
        ));
        return;
    }

    if response.status == 200 {
        (deps.on_debug)("[bridge] Session title updated successfully");
    } else {
        let parsed = parse_json_body(&response.body);
        let detail = extract_error_detail(parsed.as_ref());
        (deps.on_debug)(&status_with_detail(
            "[bridge] Session title update failed with status",
            response.status,
            detail.as_ref(),
        ));
    }
}

#[derive(Serialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct TitleBody<'a> {
    title: &'a str,
}

#[cfg(test)]
mod reqwest_http_client_tests {
    use super::*;
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    fn read_http_request_head(stream: &mut std::net::TcpStream) -> String {
        let mut buf = [0u8; 4096];
        let mut received = Vec::new();
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    received.extend_from_slice(&buf[..n]);
                    if received.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&received).into_owned()
    }

    #[test]
    fn reqwest_http_client_refuses_redirects_without_following() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let leaked_target_hits = Arc::new(AtomicUsize::new(0));

        let hits_server = Arc::clone(&hits);
        let leaked_server = Arc::clone(&leaked_target_hits);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            let req = read_http_request_head(&mut stream);
            hits_server.fetch_add(1, Ordering::SeqCst);
            if req.starts_with("GET /leaked ") {
                leaked_server.fetch_add(1, Ordering::SeqCst);
            }
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{addr}/leaked\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredirect"
            );
            stream
                .write_all(reply.as_bytes())
                .expect("write redirect response");
            let _ = stream.flush();
        });

        let client = ReqwestHttpClient::new();
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_owned(),
            "Bearer synthetic-bridge-token".to_owned(),
        );
        let response = client
            .request(HttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/start"),
                headers,
                body: None,
                timeout_ms: Some(5_000),
                abort_signal: None,
            })
            .expect("302 response should be returned without following redirect");

        server.join().expect("server thread join");
        assert_eq!(response.status, 302);
        assert_eq!(response.body, "redirect");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(leaked_target_hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn reqwest_http_client_enforces_response_size_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener local addr");

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept client");
                let req = read_http_request_head(&mut stream);
                let reply = if req.starts_with("GET /exact ") {
                    let body = "a".repeat(64);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{body}"
                    )
                } else if req.starts_with("GET /over-streaming ") {
                    // Omit Content-Length so the streaming `take(limit + 1)` bound is exercised.
                    let body = "b".repeat(65);
                    format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}")
                } else {
                    let body = "c".repeat(128);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\n{body}"
                    )
                };
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });

        let client = ReqwestHttpClient::with_max_response_bytes(64);

        let exact = client
            .request(HttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/exact"),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: Some(5_000),
                abort_signal: None,
            })
            .expect("body exactly at cap should succeed");
        assert_eq!(exact.status, 200);
        assert_eq!(exact.body.len(), 64);

        let over_streaming = client
            .request(HttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/over-streaming"),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: Some(5_000),
                abort_signal: None,
            })
            .expect_err("streaming body exceeding cap must fail");
        assert!(
            over_streaming.message.contains("exceeds 64 bytes"),
            "unexpected error: {}",
            over_streaming.message
        );

        let over_header = client
            .request(HttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/over-header"),
                headers: BTreeMap::new(),
                body: None,
                timeout_ms: Some(5_000),
                abort_signal: None,
            })
            .expect_err("Content-Length exceeding cap must fail");
        assert!(
            over_header.message.contains("exceeds 64 bytes"),
            "unexpected error: {}",
            over_header.message
        );

        server.join().expect("server thread join");
    }
}
