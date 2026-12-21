//! Deterministic tests for `rust/session_runner.rs`.
//!
//! Most tests use in-memory seams; the Windows process-adapter regression test
//! spawns one local `cmd.exe` to inspect its actual environment. No network or
//! filesystem writes outside in-memory sinks are involved.

use super::*;
use serde_json::json;
use std::collections::VecDeque;
#[cfg(windows)]
use std::io::Read;
use std::io::{self, Cursor, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ── Test doubles ────────────────────────────────────────────────────────────

struct FixedClock(i64);

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

fn clock(ms: i64) -> Arc<dyn Clock> {
    Arc::new(FixedClock(ms))
}

type Log = Arc<Mutex<Vec<String>>>;

fn debug_sink() -> (DebugFn, Log) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    let cb: DebugFn = Arc::new(move |message: &str| {
        sink.lock().unwrap().push(message.to_owned());
    });
    (cb, log)
}

fn logged(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct MockChild {
    pid: Option<u32>,
    stdout: Mutex<Option<String>>,
    stderr: Mutex<Option<String>>,
    stdin: Mutex<Option<SharedBuf>>,
    exit: Mutex<Option<ChildExit>>,
    terminated: AtomicUsize,
    force_terminated: AtomicUsize,
}

impl MockChild {
    fn new(pid: Option<u32>, stdout: &str, stderr: &str, exit: ChildExit) -> Arc<Self> {
        Arc::new(Self {
            pid,
            stdout: Mutex::new(Some(stdout.to_owned())),
            stderr: Mutex::new(Some(stderr.to_owned())),
            stdin: Mutex::new(Some(SharedBuf::default())),
            exit: Mutex::new(Some(exit)),
            terminated: AtomicUsize::new(0),
            force_terminated: AtomicUsize::new(0),
        })
    }
}

struct SharedChild(Arc<MockChild>);

impl ChildProcess for SharedChild {
    fn pid(&self) -> Option<u32> {
        self.0.pid
    }

    fn take_stdout(&self) -> Option<Box<dyn BufRead + Send>> {
        self.0
            .stdout
            .lock()
            .unwrap()
            .take()
            .map(|text| Box::new(Cursor::new(text)) as Box<dyn BufRead + Send>)
    }

    fn take_stderr(&self) -> Option<Box<dyn BufRead + Send>> {
        self.0
            .stderr
            .lock()
            .unwrap()
            .take()
            .map(|text| Box::new(Cursor::new(text)) as Box<dyn BufRead + Send>)
    }

    fn take_stdin(&self) -> Option<Box<dyn Write + Send>> {
        self.0
            .stdin
            .lock()
            .unwrap()
            .clone()
            .map(|writer| Box::new(writer) as Box<dyn Write + Send>)
    }

    fn terminate(&self) {
        self.0.terminated.fetch_add(1, Ordering::SeqCst);
    }

    fn force_terminate(&self) {
        self.0.force_terminated.fetch_add(1, Ordering::SeqCst);
    }

    fn wait(&self) -> ChildExit {
        self.0.exit.lock().unwrap().take().unwrap_or(ChildExit {
            code: None,
            signal: None,
        })
    }
}

#[derive(Clone, Default)]
struct MockProcess {
    inner: Arc<MockProcessInner>,
}

#[derive(Default)]
struct MockProcessInner {
    next: Mutex<Option<Result<Arc<MockChild>, String>>>,
    specs: Mutex<Vec<ChildSpec>>,
}

impl MockProcess {
    fn succeeding(child: Arc<MockChild>) -> Self {
        let process = Self::default();
        *process.inner.next.lock().unwrap() = Some(Ok(child));
        process
    }

    fn failing(message: &str) -> Self {
        let process = Self::default();
        *process.inner.next.lock().unwrap() = Some(Err(message.to_owned()));
        process
    }

    fn specs(&self) -> Vec<ChildSpec> {
        self.inner.specs.lock().unwrap().clone()
    }
}

impl ProcessSpawn for MockProcess {
    fn spawn(&self, spec: &ChildSpec) -> Result<Box<dyn ChildProcess>, String> {
        self.inner.specs.lock().unwrap().push(spec.clone());
        match self.inner.next.lock().unwrap().take() {
            Some(Ok(child)) => Ok(Box::new(SharedChild(child))),
            Some(Err(error)) => Err(error),
            None => Err("mock process exhausted".to_owned()),
        }
    }
}

fn spawner_deps(
    verbose: bool,
    debug_file: Option<&str>,
    permission_mode: Option<&str>,
) -> SessionSpawnerDeps {
    let (on_debug, _) = debug_sink();
    SessionSpawnerDeps {
        exec_path: "/usr/bin/claude".to_owned(),
        script_args: vec!["/opt/cli.js".to_owned()],
        env: BTreeMap::from([
            ("KEEP".to_owned(), "1".to_owned()),
            ("CLAUDE_CODE_OAUTH_TOKEN".to_owned(), "old".to_owned()),
        ]),
        verbose,
        sandbox: true,
        debug_file: debug_file.map(str::to_owned),
        permission_mode: permission_mode.map(str::to_owned),
        user_type: None,
        tmp_dir: Some("/tmp".to_owned()),
        on_debug,
        on_activity: None,
        on_permission_request: None,
        stderr_forward: None,
        transcript_factory: None,
        clock: clock(1_700_000_000_000),
    }
}

fn opts(session_id: &str) -> SessionSpawnOpts {
    SessionSpawnOpts {
        session_id: session_id.to_owned(),
        sdk_url: "wss://example.test/sdk".to_owned(),
        access_token: "tok".to_owned(),
        use_ccr_v2: false,
        worker_epoch: None,
        on_first_user_message: None,
    }
}

// ── safeFilenameId ─────────────────────────────────────────────────────────

#[test]
fn safe_filename_id_keeps_allowed_characters() {
    assert_eq!(safe_filename_id("abc-123_XYZ"), "abc-123_XYZ");
}

#[test]
fn safe_filename_id_replaces_path_traversal_characters() {
    // Legacy's regex is `[^a-zA-Z0-9_-]`, so `.` and `/` both become `_`.
    assert_eq!(safe_filename_id("../a/b"), "___a_b");
    assert_eq!(safe_filename_id("a.b c"), "a_b_c");
    assert_eq!(safe_filename_id(""), "");
}

#[test]
fn safe_filename_id_replaces_one_underscore_per_utf16_unit() {
    // An astral character is two UTF-16 code units, so JS's replace emits "__".
    assert_eq!(safe_filename_id("a\u{1F600}b"), "a__b");
    // A BMP non-ASCII character is one code unit.
    assert_eq!(safe_filename_id("aé"), "a_");
}

// ── toolSummary ────────────────────────────────────────────────────────────

#[test]
fn tool_summary_uses_known_verbs_and_path_fields() {
    assert_eq!(
        tool_summary("Read", &json!({"file_path": "/x/y"})),
        "Reading /x/y"
    );
    assert_eq!(
        tool_summary("Edit", &json!({"filePath": "a.rs"})),
        "Editing a.rs"
    );
    assert_eq!(
        tool_summary("Glob", &json!({"pattern": "**/*.rs"})),
        "Searching **/*.rs"
    );
    assert_eq!(
        tool_summary("WebFetch", &json!({"url": "https://x.test"})),
        "Fetching https://x.test"
    );
    assert_eq!(
        tool_summary("WebSearch", &json!({"query": "rust"})),
        "Searching rust"
    );
}

#[test]
fn tool_summary_falls_back_to_tool_name_and_verb_only() {
    assert_eq!(tool_summary("Custom", &json!({})), "Custom");
    assert_eq!(
        tool_summary("Read", &json!({"file_path": "/x"})),
        "Reading /x"
    );
}

#[test]
fn tool_summary_truncates_command_at_60_utf16_units() {
    let command = "a".repeat(70);
    let summary = tool_summary("Bash", &json!({ "command": command }));
    assert_eq!(summary, format!("Running {}", "a".repeat(60)));
}

#[test]
fn tool_summary_nullish_chain_stops_at_empty_string() {
    // "" is not nullish, so the chain does not fall through to pattern; then
    // the JS truthiness check on the raw value makes it verb-only.
    assert_eq!(
        tool_summary("Read", &json!({"file_path": "", "pattern": "p"})),
        "Reading"
    );
    assert_eq!(
        tool_summary("Read", &json!({"file_path": null, "pattern": "p"})),
        "Reading p"
    );
}

#[test]
fn tool_summary_falsy_scalars_render_verb_only() {
    assert_eq!(
        tool_summary("Read", &json!({"file_path": false})),
        "Reading"
    );
    assert_eq!(tool_summary("Read", &json!({"file_path": 0})), "Reading");
    assert_eq!(
        tool_summary("Read", &json!({"file_path": "/x"})),
        "Reading /x"
    );
}

// ── inputPreview ───────────────────────────────────────────────────────────

#[test]
fn input_preview_includes_at_most_three_string_fields() {
    let input = json!({"a": "1", "b": "2", "c": "3", "d": "4"});
    // serde_json's default map ordering is alphabetical.
    assert_eq!(input_preview(&input), "a=\"1\" b=\"2\" c=\"3\"");
}

#[test]
fn input_preview_skips_non_strings_and_truncates_at_100() {
    let long = "z".repeat(120);
    let input = json!({"n": 5, "s": long});
    assert_eq!(input_preview(&input), format!("s=\"{}\"", "z".repeat(100)));
    assert_eq!(input_preview(&json!({})), "");
    assert_eq!(input_preview(&json!("not-an-object")), "");
}

// ── debugTruncate ──────────────────────────────────────────────────────────

#[test]
fn debug_truncate_flattens_newlines() {
    assert_eq!(debug_truncate("a\nb"), "a\\nb");
}

#[test]
fn debug_truncate_marks_over_limit_with_original_length() {
    let long = "x".repeat(2005);
    let out = debug_truncate(&long);
    assert_eq!(out, format!("{}... (2005 chars)", "x".repeat(2000)));
}

#[test]
fn debug_truncate_keeps_exactly_limit() {
    let exact = "x".repeat(2000);
    assert_eq!(debug_truncate(&exact), exact);
}

// ── extractActivities ──────────────────────────────────────────────────────

#[test]
fn extract_activities_ignores_invalid_and_non_object_json() {
    let (on_debug, log) = debug_sink();
    assert!(extract_activities("not json", "s", 1, on_debug.as_ref()).is_empty());
    assert!(extract_activities("42", "s", 1, on_debug.as_ref()).is_empty());
    assert!(extract_activities("\"x\"", "s", 1, on_debug.as_ref()).is_empty());
    assert!(logged(&log).is_empty());
}

#[test]
fn extract_activities_reads_tool_use_and_text_blocks_in_order() {
    let line = json!({
        "type": "assistant",
        "message": {
            "content": [
                {"type": "tool_use", "name": "Edit", "input": {"file_path": "/a.rs"}},
                {"type": "text", "text": "hello"}
            ]
        }
    })
    .to_string();
    let (on_debug, log) = debug_sink();
    let activities = extract_activities(&line, "sess", 42, on_debug.as_ref());
    assert_eq!(
        activities,
        vec![
            SessionActivity {
                kind: SessionActivityType::ToolStart,
                summary: "Editing /a.rs".to_owned(),
                timestamp: 42
            },
            SessionActivity {
                kind: SessionActivityType::Text,
                summary: "hello".to_owned(),
                timestamp: 42
            },
        ]
    );
    assert_eq!(
        logged(&log),
        vec![
            "[bridge:activity] sessionId=sess tool_use name=Edit file_path=\"/a.rs\"".to_owned(),
            "[bridge:activity] sessionId=sess text \"hello\"".to_owned(),
        ]
    );
}

#[test]
fn extract_activities_truncates_text_summary_to_80_and_debug_to_100() {
    let line = json!({
        "type": "assistant",
        "message": {"content": [{"type": "text", "text": "t".repeat(120)}]}
    })
    .to_string();
    let (on_debug, log) = debug_sink();
    let activities = extract_activities(&line, "s", 1, on_debug.as_ref());
    assert_eq!(activities[0].summary, "t".repeat(80));
    assert_eq!(
        logged(&log)[0],
        format!("[bridge:activity] sessionId=s text \"{}\"", "t".repeat(100))
    );
}

#[test]
fn extract_activities_skips_empty_text_and_non_object_blocks() {
    let line = json!({
        "type": "assistant",
        "message": {"content": ["x", {"type": "text", "text": ""}]}
    })
    .to_string();
    let (on_debug, _) = debug_sink();
    assert!(extract_activities(&line, "s", 1, on_debug.as_ref()).is_empty());
}

#[test]
fn extract_activities_missing_message_or_array_content_is_empty() {
    let (on_debug, _) = debug_sink();
    assert!(extract_activities(r#"{"type":"assistant"}"#, "s", 1, on_debug.as_ref()).is_empty());
    assert!(
        extract_activities(
            r#"{"type":"assistant","message":{"content":"x"}}"#,
            "s",
            1,
            on_debug.as_ref()
        )
        .is_empty()
    );
}

#[test]
fn extract_activities_result_success() {
    let line = r#"{"type":"result","subtype":"success"}"#;
    let (on_debug, log) = debug_sink();
    let activities = extract_activities(line, "s", 7, on_debug.as_ref());
    assert_eq!(
        activities,
        vec![SessionActivity {
            kind: SessionActivityType::Result,
            summary: "Session completed".to_owned(),
            timestamp: 7
        }]
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge:activity] sessionId=s result subtype=success".to_owned()]
    );
}

#[test]
fn extract_activities_result_error_uses_first_error() {
    let line = r#"{"type":"result","subtype":"error_during_execution","errors":["boom"]}"#;
    let (on_debug, log) = debug_sink();
    let activities = extract_activities(line, "s", 7, on_debug.as_ref());
    assert_eq!(activities[0].kind, SessionActivityType::Error);
    assert_eq!(activities[0].summary, "boom");
    assert_eq!(
        logged(&log),
        vec![
            "[bridge:activity] sessionId=s result subtype=error_during_execution error=\"boom\""
                .to_owned()
        ]
    );
}

#[test]
fn extract_activities_result_error_without_errors_field() {
    let line = r#"{"type":"result","subtype":"budget_exceeded"}"#;
    let (on_debug, log) = debug_sink();
    let activities = extract_activities(line, "s", 7, on_debug.as_ref());
    assert_eq!(activities[0].summary, "Error: budget_exceeded");
    assert_eq!(
        logged(&log)[0],
        "[bridge:activity] sessionId=s result subtype=budget_exceeded error=\"Error: budget_exceeded\""
    );
}

#[test]
fn extract_activities_result_without_subtype_logs_undefined() {
    let (on_debug, log) = debug_sink();
    assert!(extract_activities(r#"{"type":"result"}"#, "s", 7, on_debug.as_ref()).is_empty());
    assert_eq!(
        logged(&log),
        vec!["[bridge:activity] sessionId=s result subtype=undefined".to_owned()]
    );
}

// ── extractUserMessageText ─────────────────────────────────────────────────

#[test]
fn user_message_text_reads_string_content_and_trims() {
    let msg = json!({"type": "user", "message": {"content": "  hello  "}});
    assert_eq!(extract_user_message_text(&msg).as_deref(), Some("hello"));
}

#[test]
fn user_message_text_reads_first_text_block() {
    let msg = json!({
        "type": "user",
        "message": {"content": [{"type": "tool_result"}, {"type": "text", "text": " hi "}]}
    });
    assert_eq!(extract_user_message_text(&msg).as_deref(), Some("hi"));
}

#[test]
fn user_message_text_skips_tool_results_and_synthetic_messages() {
    let tool_result = json!({
        "parent_tool_use_id": "tool-1",
        "message": {"content": "x"}
    });
    assert_eq!(extract_user_message_text(&tool_result), None);

    let synthetic = json!({"isSynthetic": true, "message": {"content": "x"}});
    assert_eq!(extract_user_message_text(&synthetic), None);

    let replay = json!({"isReplay": true, "message": {"content": "x"}});
    assert_eq!(extract_user_message_text(&replay), None);
}

#[test]
fn user_message_text_ignores_whitespace_and_non_text_blocks() {
    let blank = json!({"message": {"content": "   "}});
    assert_eq!(extract_user_message_text(&blank), None);
    let tool_only = json!({"message": {"content": [{"type": "tool_result"}]}});
    assert_eq!(extract_user_message_text(&tool_only), None);
}

// ── argv / env construction ────────────────────────────────────────────────

#[test]
fn child_args_match_legacy_order() {
    let deps = spawner_deps(false, None, None);
    let args = build_child_args(&deps, &opts("sid"), None);
    assert_eq!(
        args,
        vec![
            "/opt/cli.js",
            "--print",
            "--sdk-url",
            "wss://example.test/sdk",
            "--session-id",
            "sid",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--replay-user-messages",
        ]
    );
}

#[test]
fn child_args_append_verbose_debug_and_permission_mode() {
    let deps = spawner_deps(true, Some("/tmp/d.log"), Some("acceptEdits"));
    let args = build_child_args(&deps, &opts("sid"), Some("/tmp/d-sid.log"));
    assert_eq!(
        args[args.len() - 5..]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "--verbose",
            "--debug-file",
            "/tmp/d-sid.log",
            "--permission-mode",
            "acceptEdits",
        ]
    );
}

#[test]
fn child_args_skip_empty_permission_mode_and_debug_file() {
    let deps = spawner_deps(false, None, Some(""));
    let args = build_child_args(&deps, &opts("sid"), None);
    assert!(!args.iter().any(|arg| arg == "--permission-mode"));
    let args = build_child_args(&deps, &opts("sid"), Some(""));
    assert!(!args.iter().any(|arg| arg == "--debug-file"));
}

#[test]
fn child_env_strips_oauth_and_sets_bridge_vars() {
    let deps = spawner_deps(false, None, None);
    let env = build_child_env(&deps, &opts("sid"));
    assert_eq!(env.get("KEEP").map(String::as_str), Some("1"));
    assert_eq!(env.get("CLAUDE_CODE_OAUTH_TOKEN"), None);
    assert_eq!(
        env.get("CLAUDE_CODE_ENVIRONMENT_KIND").map(String::as_str),
        Some("bridge")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_FORCE_SANDBOX").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
            .map(String::as_str),
        Some("tok")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(env.get("CLAUDE_CODE_USE_CCR_V2"), None);
}

#[cfg(windows)]
#[test]
fn std_process_spawn_scrubs_inherited_oauth_token_and_keeps_session_env() {
    let _env = crate::env_guard::EnvGuard::set("CLAUDE_CODE_OAUTH_TOKEN", "inherited-parent-token");
    let deps = spawner_deps(false, None, None);
    let options = opts("sid");
    let spec = ChildSpec {
        exec_path: "cmd.exe".to_owned(),
        args: vec![
            "/C".to_owned(),
            "if defined CLAUDE_CODE_OAUTH_TOKEN (echo OAUTH=present) else (echo OAUTH=absent) & echo KEEP=%KEEP% & echo KIND=%CLAUDE_CODE_ENVIRONMENT_KIND% & echo SESSION=%CLAUDE_CODE_SESSION_ACCESS_TOKEN% & echo INGRESS=%CLAUDE_CODE_POST_FOR_SESSION_INGRESS_V2%".to_owned(),
        ],
        cwd: std::env::current_dir().unwrap().to_string_lossy().into_owned(),
        env: build_child_env(&deps, &options),
        windows_hide: true,
    };

    let child = StdProcessSpawn.spawn(&spec).unwrap();
    let mut stdout = child.take_stdout().unwrap();
    let mut output = String::new();
    stdout.read_to_string(&mut output).unwrap();
    let exit = child.wait();

    assert_eq!(exit.code, Some(0), "child output: {output}");
    assert!(output.contains("OAUTH=absent"), "child output: {output}");
    assert!(output.contains("KEEP=1"), "child output: {output}");
    assert!(output.contains("KIND=bridge"), "child output: {output}");
    assert!(output.contains("SESSION=tok"), "child output: {output}");
    assert!(output.contains("INGRESS=1"), "child output: {output}");
}

#[test]
fn child_env_ccr_v2_includes_epoch() {
    let deps = spawner_deps(false, None, None);
    let mut options = opts("sid");
    options.use_ccr_v2 = true;
    options.worker_epoch = Some(9);
    let env = build_child_env(&deps, &options);
    assert_eq!(
        env.get("CLAUDE_CODE_USE_CCR_V2").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        env.get("CLAUDE_CODE_WORKER_EPOCH").map(String::as_str),
        Some("9")
    );
}

#[test]
fn child_env_ccr_v2_without_epoch_matches_js_string_undefined() {
    let deps = spawner_deps(false, None, None);
    let mut options = opts("sid");
    options.use_ccr_v2 = true;
    let env = build_child_env(&deps, &options);
    assert_eq!(
        env.get("CLAUDE_CODE_WORKER_EPOCH").map(String::as_str),
        Some("undefined")
    );
}

#[test]
fn sandbox_false_omits_force_sandbox() {
    let mut deps = spawner_deps(false, None, None);
    deps.sandbox = false;
    let env = build_child_env(&deps, &opts("sid"));
    assert_eq!(env.get("CLAUDE_CODE_FORCE_SANDBOX"), None);
}

// ── debug/transcript path resolution ───────────────────────────────────────

#[test]
fn debug_file_suffix_is_inserted_before_extension() {
    let deps = spawner_deps(false, Some("/tmp/bridge/debug.log"), None);
    assert_eq!(
        resolve_debug_file(&deps, "sid").as_deref(),
        Some("/tmp/bridge/debug-sid.log")
    );
}

#[test]
fn debug_file_without_extension_gets_suffix_appended() {
    let deps = spawner_deps(false, Some("/tmp/debug"), None);
    assert_eq!(
        resolve_debug_file(&deps, "sid").as_deref(),
        Some("/tmp/debug-sid")
    );
}

#[test]
fn leading_dot_is_not_treated_as_extension() {
    let deps = spawner_deps(false, Some(".log"), None);
    assert_eq!(
        resolve_debug_file(&deps, "sid").as_deref(),
        Some(".log-sid")
    );
}

#[test]
fn verbose_generates_temp_debug_file() {
    let deps = spawner_deps(true, None, None);
    let path = resolve_debug_file(&deps, "sid").unwrap();
    assert!(path.ends_with("bridge-session-sid.log"), "{path}");
    assert!(path.contains("claude"), "{path}");
}

#[test]
fn ant_user_type_generates_temp_debug_file() {
    let mut deps = spawner_deps(false, None, None);
    deps.user_type = Some("ant".to_owned());
    assert!(resolve_debug_file(&deps, "sid").is_some());
    deps.user_type = Some("external".to_owned());
    assert!(resolve_debug_file(&deps, "sid").is_none());
}

#[test]
fn transcript_path_uses_configured_debug_dirname() {
    // Callers pass the already-sanitized `safeFilenameId`.
    let path = transcript_path("/tmp/bridge/debug.log", "a_b");
    assert!(path.ends_with("bridge-transcript-a_b.jsonl"), "{path}");
    let bare = transcript_path("debug.log", "sid");
    assert_eq!(bare, "bridge-transcript-sid.jsonl");
}

// ── SessionMachine state machine ───────────────────────────────────────────

fn machine_config() -> MachineConfig {
    let (on_debug, _) = debug_sink();
    MachineConfig {
        session_id: "sess".to_owned(),
        pid: Some(7),
        verbose: false,
        access_token: "tok".to_owned(),
        clock: clock(1000),
        on_debug,
        on_activity: None,
        on_permission_request: None,
        on_first_user_message: None,
        stderr_forward: None,
        transcript: None,
    }
}

struct FailingWriter;

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::Other, "disk full"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn machine_routes_stdout_activity_and_debug_in_order() {
    let (on_debug, log) = debug_sink();
    let seen: Arc<Mutex<Vec<(String, SessionActivity)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let on_activity: ActivityFn = Arc::new(move |session: &str, activity: &SessionActivity| {
        sink.lock()
            .unwrap()
            .push((session.to_owned(), activity.clone()));
    });
    let mut config = machine_config();
    config.on_debug = on_debug;
    config.on_activity = Some(on_activity);
    let done = Arc::new(DoneLatch::new());
    let mut machine = SessionMachine::new(config, Arc::clone(&done));

    let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
    machine.on_stdout_line(line);

    assert_eq!(
        machine.activities(),
        vec![SessionActivity {
            kind: SessionActivityType::ToolStart,
            summary: "Reading /x".to_owned(),
            timestamp: 1000
        }]
    );
    assert_eq!(machine.current_activity(), machine.activities().pop());
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(seen.lock().unwrap()[0].0, "sess");
    assert_eq!(
        logged(&log),
        vec![
            format!("[bridge:ws] sessionId=sess <<< {line}"),
            "[bridge:activity] sessionId=sess tool_use name=Read file_path=\"/x\"".to_owned(),
        ]
    );
}

#[test]
fn machine_keeps_only_the_last_ten_activities_in_order() {
    let mut machine = SessionMachine::new(machine_config(), Arc::new(DoneLatch::new()));
    for index in 0..12 {
        let line = json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": format!("m{index}")}]}
        })
        .to_string();
        machine.on_stdout_line(&line);
    }
    let summaries: Vec<String> = machine
        .activities()
        .into_iter()
        .map(|activity| activity.summary)
        .collect();
    assert_eq!(
        summaries,
        (2..12).map(|index| format!("m{index}")).collect::<Vec<_>>()
    );
    assert_eq!(
        machine.current_activity().unwrap().summary,
        "m11".to_owned()
    );
}

#[test]
fn machine_keeps_only_the_last_ten_stderr_lines() {
    let mut machine = SessionMachine::new(machine_config(), Arc::new(DoneLatch::new()));
    for index in 0..12 {
        machine.on_stderr_line(&format!("l{index}"));
    }
    assert_eq!(
        machine.last_stderr(),
        (2..12).map(|index| format!("l{index}")).collect::<Vec<_>>()
    );
}

#[test]
fn machine_verbose_forwards_stdout_and_stderr_to_bridge_stderr() {
    let forwarded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&forwarded);
    let mut config = machine_config();
    config.verbose = true;
    config.stderr_forward = Some(Arc::new(move |line: &str| {
        sink.lock().unwrap().push(line.to_owned());
    }));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.on_stdout_line(r#"{"type":"result","subtype":"success"}"#);
    machine.on_stderr_line("warn");
    assert_eq!(
        *forwarded.lock().unwrap(),
        vec![
            "{\"type\":\"result\",\"subtype\":\"success\"}\n".to_owned(),
            "warn\n".to_owned(),
        ]
    );
}

#[test]
fn machine_non_verbose_does_not_forward() {
    let forwarded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&forwarded);
    let mut config = machine_config();
    config.stderr_forward = Some(Arc::new(move |line: &str| {
        sink.lock().unwrap().push(line.to_owned());
    }));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.on_stdout_line("");
    machine.on_stderr_line("warn");
    assert!(forwarded.lock().unwrap().is_empty());
}

#[test]
fn machine_first_user_message_fires_once_and_skips_synthetic() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut config = machine_config();
    config.on_first_user_message = Some(Arc::new(move |text: &str| {
        sink.lock().unwrap().push(text.to_owned());
    }));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));

    machine.on_stdout_line(r#"{"type":"user","isSynthetic":true,"message":{"content":"nope"}}"#);
    assert!(!machine.first_user_message_seen());
    machine.on_stdout_line(r#"{"type":"user","message":{"content":" first "}}"#);
    machine.on_stdout_line(r#"{"type":"user","message":{"content":"second"}}"#);
    assert!(machine.first_user_message_seen());
    assert_eq!(*seen.lock().unwrap(), vec!["first".to_owned()]);
}

#[test]
fn machine_permission_request_passes_the_original_access_token() {
    let seen: Arc<Mutex<Vec<(String, PermissionRequest, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut config = machine_config();
    config.on_permission_request = Some(Arc::new(
        move |session: &str, request: &PermissionRequest, token: &str| {
            sink.lock()
                .unwrap()
                .push((session.to_owned(), request.clone(), token.to_owned()));
        },
    ));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.on_stdout_line(
        r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"tool_use_id":"t1"}}"#,
    );
    // Non-permission control requests are ignored.
    machine.on_stdout_line(
        r#"{"type":"control_request","request_id":"r2","request":{"subtype":"interrupt"}}"#,
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "sess");
    assert_eq!(seen[0].1.request.tool_name, "Bash");
    assert_eq!(seen[0].1.request.tool_use_id, "t1");
    assert_eq!(seen[0].1.request.input, json!({"command": "ls"}));
    assert_eq!(seen[0].2, "tok");
}

#[test]
fn machine_permission_callback_keeps_the_spawn_token_after_refresh() {
    // `sessionRunner.ts:425-429` passes `opts.accessToken`, not the mutable
    // `handle.accessToken`, so a token refresh must not change this callback.
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut config = machine_config();
    config.on_permission_request = Some(Arc::new(
        move |_session: &str, _request: &PermissionRequest, token: &str| {
            sink.lock().unwrap().push(token.to_owned());
        },
    ));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.set_access_token("refreshed");
    assert_eq!(machine.access_token(), "refreshed");
    machine.on_stdout_line(
        r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{},"tool_use_id":"t1"}}"#,
    );
    assert_eq!(*seen.lock().unwrap(), vec!["tok".to_owned()]);
}

#[test]
fn machine_close_interrupted_on_sigterm_or_sigint() {
    for signal in ["SIGTERM", "SIGINT"] {
        let (on_debug, log) = debug_sink();
        let mut config = machine_config();
        config.on_debug = on_debug;
        let done = Arc::new(DoneLatch::new());
        let mut machine = SessionMachine::new(config, Arc::clone(&done));
        machine.on_close(None, Some(signal.to_owned()));
        assert_eq!(done.status(), Some(SessionDoneStatus::Interrupted));
        assert_eq!(
            logged(&log),
            vec![format!(
                "[bridge:session] sessionId=sess interrupted signal={signal} pid=7"
            )]
        );
    }
}

#[test]
fn machine_close_completed_only_for_exit_code_zero() {
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    let done = Arc::new(DoneLatch::new());
    let mut machine = SessionMachine::new(config, Arc::clone(&done));
    machine.on_close(Some(0), None);
    assert_eq!(done.status(), Some(SessionDoneStatus::Completed));
    assert_eq!(
        logged(&log),
        vec!["[bridge:session] sessionId=sess completed exit_code=0 pid=7".to_owned()]
    );
}

#[test]
fn machine_close_failed_for_nonzero_and_null_exit_code() {
    let done = Arc::new(DoneLatch::new());
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    let mut machine = SessionMachine::new(config, Arc::clone(&done));
    machine.on_close(Some(1), None);
    assert_eq!(done.status(), Some(SessionDoneStatus::Failed));
    assert_eq!(
        logged(&log),
        vec!["[bridge:session] sessionId=sess failed exit_code=1 pid=7".to_owned()]
    );

    let done = Arc::new(DoneLatch::new());
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    let mut machine = SessionMachine::new(config, Arc::clone(&done));
    machine.on_close(None, Some("SIGKILL".to_owned()));
    assert_eq!(done.status(), Some(SessionDoneStatus::Failed));
    assert_eq!(
        logged(&log),
        vec!["[bridge:session] sessionId=sess failed exit_code=null pid=7".to_owned()]
    );
}

#[test]
fn machine_done_latch_resolves_only_once() {
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    let done = Arc::new(DoneLatch::new());
    let mut machine = SessionMachine::new(config, Arc::clone(&done));
    machine.on_close(Some(0), None);
    machine.on_error("late");
    assert_eq!(done.status(), Some(SessionDoneStatus::Completed));
    // The error handler still logs, matching legacy's unconditional debug call.
    assert_eq!(
        logged(&log),
        vec![
            "[bridge:session] sessionId=sess completed exit_code=0 pid=7".to_owned(),
            "[bridge:session] sessionId=sess spawn error: late".to_owned(),
        ]
    );
}

#[test]
fn machine_error_resolves_failed() {
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    let done = Arc::new(DoneLatch::new());
    let mut machine = SessionMachine::new(config, Arc::clone(&done));
    machine.on_error("ENOENT");
    assert_eq!(done.status(), Some(SessionDoneStatus::Failed));
    assert_eq!(
        logged(&log),
        vec!["[bridge:session] sessionId=sess spawn error: ENOENT".to_owned()]
    );
}

#[test]
fn machine_writes_raw_lines_to_the_transcript() {
    let transcript = SharedBuf::default();
    let mut config = machine_config();
    config.transcript = Some(Box::new(transcript.clone()));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.on_stdout_line(r#"{"type":"result","subtype":"success"}"#);
    assert_eq!(
        transcript.text(),
        "{\"type\":\"result\",\"subtype\":\"success\"}\n"
    );
}

#[test]
fn machine_transcript_write_error_is_logged_once_and_disables_sink() {
    let (on_debug, log) = debug_sink();
    let mut config = machine_config();
    config.on_debug = on_debug;
    config.transcript = Some(Box::new(FailingWriter));
    let mut machine = SessionMachine::new(config, Arc::new(DoneLatch::new()));
    machine.on_stdout_line("a");
    machine.on_stdout_line("b");
    let errors: Vec<String> = logged(&log)
        .into_iter()
        .filter(|message| message.starts_with("[bridge:session] Transcript write error:"))
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(
        errors[0],
        "[bridge:session] Transcript write error: disk full".to_owned()
    );
}

// ── Spawner lifecycle with a mock process ──────────────────────────────────

fn spawn_with(
    deps: SessionSpawnerDeps,
    process: MockProcess,
    options: SessionSpawnOpts,
    dir: &str,
) -> (Box<dyn SessionHandle>, MockProcess) {
    let spawner = SessionRunnerSpawner::new(Arc::new(deps), process.clone());
    let handle = spawner.spawn(&options, dir).unwrap();
    (handle, process)
}

#[test]
fn spawner_builds_spec_and_routes_events_through_the_handle() {
    let (on_debug, log) = debug_sink();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let mut deps = spawner_deps(false, None, None);
    deps.on_debug = on_debug;
    deps.on_activity = Some(Arc::new(|_session: &str, activity: &SessionActivity| {
        let _ = activity;
    }));

    let tool_line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#;
    let user_line = r#"{"type":"user","message":{"content":"hello from user"}}"#;
    let stdout = format!("{tool_line}\n{user_line}\n");
    let child = MockChild::new(
        Some(4321),
        &stdout,
        "warn\n",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let process = MockProcess::succeeding(Arc::clone(&child));

    let mut options = opts("sid");
    options.on_first_user_message = Some(Arc::new(move |text: &str| {
        sink.lock().unwrap().push(text.to_owned());
    }));

    let (handle, process) = spawn_with(deps, process, options, "/work");

    assert_eq!(
        handle.wait_for_done(Duration::from_secs(2)),
        Some(SessionDoneStatus::Completed)
    );
    assert_eq!(handle.pid(), Some(4321));
    assert_eq!(
        handle
            .activities()
            .iter()
            .map(|activity| activity.summary.clone())
            .collect::<Vec<_>>(),
        vec!["Reading /x"]
    );
    assert_eq!(handle.last_stderr(), vec!["warn".to_owned()]);
    assert_eq!(*seen.lock().unwrap(), vec!["hello from user".to_owned()]);

    let specs = process.specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].exec_path, "/usr/bin/claude");
    assert_eq!(specs[0].cwd, "/work");
    assert!(specs[0].windows_hide);
    assert_eq!(specs[0].args[0], "/opt/cli.js");
    assert!(specs[0].args.iter().any(|arg| arg == "--session-id"));
    assert_eq!(
        specs[0]
            .env
            .get("CLAUDE_CODE_SESSION_ACCESS_TOKEN")
            .map(String::as_str),
        Some("tok")
    );
    assert_eq!(specs[0].env.get("CLAUDE_CODE_OAUTH_TOKEN"), None);

    let messages = logged(&log);
    assert!(messages.contains(
        &"[bridge:session] Spawning sessionId=sid sdkUrl=wss://example.test/sdk accessToken=present"
            .to_owned()
    ));
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("[bridge:session] Child args: /opt/cli.js --print"))
    );
    assert!(messages.contains(&"[bridge:session] sessionId=sid pid=4321".to_owned()));
    assert!(
        messages
            .iter()
            .any(|message| message == &format!("[bridge:ws] sessionId=sid <<< {tool_line}"))
    );
}

#[test]
fn spawner_kill_and_force_kill_are_idempotent() {
    let child = MockChild::new(
        Some(1),
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let process = MockProcess::succeeding(Arc::clone(&child));
    let (handle, _) = spawn_with(
        spawner_deps(false, None, None),
        process,
        opts("sid"),
        "/work",
    );
    handle.kill();
    handle.kill();
    assert_eq!(child.terminated.load(Ordering::SeqCst), 1);
    handle.force_kill();
    handle.force_kill();
    assert_eq!(child.force_terminated.load(Ordering::SeqCst), 1);
}

#[test]
fn force_kill_then_kill_does_not_send_sigterm() {
    // Node sets `child.killed` on any `child.kill()` call, so the force-kill
    // makes the later SIGTERM path a no-op.
    let child = MockChild::new(
        Some(1),
        "",
        "",
        ChildExit {
            code: None,
            signal: Some("SIGKILL".to_owned()),
        },
    );
    let process = MockProcess::succeeding(Arc::clone(&child));
    let (handle, _) = spawn_with(
        spawner_deps(false, None, None),
        process,
        opts("sid"),
        "/work",
    );
    handle.force_kill();
    handle.kill();
    assert_eq!(child.force_terminated.load(Ordering::SeqCst), 1);
    assert_eq!(child.terminated.load(Ordering::SeqCst), 0);
}

#[test]
fn force_kill_does_nothing_without_a_pid() {
    let child = MockChild::new(
        None,
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let process = MockProcess::succeeding(Arc::clone(&child));
    let (handle, _) = spawn_with(
        spawner_deps(false, None, None),
        process,
        opts("sid"),
        "/work",
    );
    handle.force_kill();
    assert_eq!(child.force_terminated.load(Ordering::SeqCst), 0);
    handle.kill();
    assert_eq!(child.terminated.load(Ordering::SeqCst), 1);
}

#[test]
fn spawner_spawn_error_returns_a_failed_handle() {
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(false, None, None);
    deps.on_debug = on_debug;
    let (handle, _) = spawn_with(deps, MockProcess::failing("boom"), opts("sid"), "/work");
    assert_eq!(handle.done_status(), Some(SessionDoneStatus::Failed));
    assert_eq!(
        handle.wait_for_done(Duration::from_millis(10)),
        Some(SessionDoneStatus::Failed)
    );
    assert!(handle.pid().is_none());
    assert_eq!(
        logged(&log),
        vec![
            "[bridge:session] Spawning sessionId=sid sdkUrl=wss://example.test/sdk accessToken=present"
                .to_owned(),
            "[bridge:session] Child args: /opt/cli.js --print --sdk-url wss://example.test/sdk --session-id sid --input-format stream-json --output-format stream-json --replay-user-messages"
                .to_owned(),
            "[bridge:session] sessionId=sid spawn error: boom".to_owned(),
        ]
    );

    // A degraded handle still accepts a token refresh and logs it.
    handle.update_access_token("refreshed");
    assert_eq!(handle.access_token(), "refreshed");
    assert!(
        logged(&log).contains(
            &"[bridge:session] Sent token refresh via stdin for sessionId=sid".to_owned()
        )
    );
}

#[test]
fn spawner_update_access_token_writes_the_legacy_payload() {
    let child = MockChild::new(
        Some(9),
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let stdin = child.stdin.lock().unwrap().clone().unwrap();
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(false, None, None);
    deps.on_debug = on_debug;
    let (handle, _) = spawn_with(
        deps,
        MockProcess::succeeding(Arc::clone(&child)),
        opts("sid"),
        "/w",
    );

    handle.update_access_token("newtok");
    assert_eq!(handle.access_token(), "newtok");
    assert_eq!(
        stdin.text(),
        "{\"type\":\"update_environment_variables\",\"variables\":{\"CLAUDE_CODE_SESSION_ACCESS_TOKEN\":\"newtok\"}}\n"
    );
    assert!(
        logged(&log).contains(
            &"[bridge:session] Sent token refresh via stdin for sessionId=sid".to_owned()
        )
    );
}

#[test]
fn spawner_write_stdin_emits_debug_only_when_stdin_exists() {
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(false, None, None);
    deps.on_debug = on_debug;

    let child = MockChild::new(
        Some(1),
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let stdin = child.stdin.lock().unwrap().clone().unwrap();
    let (handle, _) = spawn_with(
        deps,
        MockProcess::succeeding(Arc::clone(&child)),
        opts("sid"),
        "/w",
    );
    handle.write_stdin("{\"x\":1}\n");
    assert_eq!(stdin.text(), "{\"x\":1}\n");
    assert!(
        logged(&log)
            .iter()
            .any(|message| message == "[bridge:ws] sessionId=sid >>> {\"x\":1}\\n")
    );
}

#[test]
fn spawner_write_stdin_without_a_child_stdin_is_silent() {
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(false, None, None);
    deps.on_debug = on_debug;
    let child = MockChild::new(
        Some(1),
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    *child.stdin.lock().unwrap() = None;
    let (handle, _) = spawn_with(
        deps,
        MockProcess::succeeding(Arc::clone(&child)),
        opts("sid"),
        "/w",
    );
    handle.write_stdin("ignored");
    assert!(
        !logged(&log)
            .iter()
            .any(|message| message.contains("[bridge:ws] sessionId=sid >>>"))
    );
}

#[test]
fn spawner_transcript_records_raw_stdout_lines() {
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(false, Some("/tmp/bridge/debug.log"), None);
    deps.on_debug = on_debug;

    let paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_paths = Arc::clone(&paths);
    let transcript = SharedBuf::default();
    let captured_transcript = transcript.clone();
    let factory: TranscriptFactory = Arc::new(move |path: &str| {
        captured_paths.lock().unwrap().push(path.to_owned());
        Ok(Box::new(captured_transcript.clone()) as Box<dyn Write + Send>)
    });
    deps.transcript_factory = Some(factory);

    let line = r#"{"type":"result","subtype":"success"}"#;
    let stdout = format!("{line}\n");
    let child = MockChild::new(
        Some(2),
        &stdout,
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let (handle, _) = spawn_with(deps, MockProcess::succeeding(child), opts("sid"), "/w");
    assert_eq!(
        handle.wait_for_done(Duration::from_secs(2)),
        Some(SessionDoneStatus::Completed)
    );

    assert_eq!(transcript.text(), format!("{line}\n"));
    let paths = paths.lock().unwrap();
    assert_eq!(paths.len(), 1);
    assert!(
        paths[0].ends_with("bridge-transcript-sid.jsonl"),
        "{}",
        paths[0]
    );
    assert!(
        logged(&log)
            .iter()
            .any(|message| message == &format!("[bridge:session] Transcript log: {}", paths[0]))
    );
}

#[test]
fn spawner_verbose_marks_access_token_present_and_missing() {
    let (on_debug, log) = debug_sink();
    let mut deps = spawner_deps(true, None, None);
    deps.on_debug = on_debug;
    let mut options = opts("sid");
    options.access_token = String::new();
    let child = MockChild::new(
        Some(3),
        "",
        "",
        ChildExit {
            code: Some(0),
            signal: None,
        },
    );
    let _ = spawn_with(deps, MockProcess::succeeding(child), options, "/w");
    assert!(logged(&log).contains(
        &"[bridge:session] Spawning sessionId=sid sdkUrl=wss://example.test/sdk accessToken=MISSING"
            .to_owned()
    ));
}

// ── createSession: mock HTTP client ────────────────────────────────────────

#[derive(Clone, Default)]
struct MockHttp {
    inner: Arc<MockHttpInner>,
}

#[derive(Default)]
struct MockHttpInner {
    requests: Mutex<Vec<HttpRequest>>,
    responses: Mutex<VecDeque<Result<HttpResponse, HttpError>>>,
}

impl MockHttp {
    fn new(responses: Vec<Result<HttpResponse, HttpError>>) -> Self {
        let mock = Self::default();
        *mock.inner.responses.lock().unwrap() = responses.into();
        mock
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.inner.requests.lock().unwrap().clone()
    }
}

impl HttpClient for MockHttp {
    fn request(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.inner.requests.lock().unwrap().push(request);
        self.inner
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(HttpError {
                    message: "mock exhausted".to_owned(),
                })
            })
    }
}

fn ok(status: u16, body: &str) -> Result<HttpResponse, HttpError> {
    Ok(HttpResponse {
        status,
        body: body.to_owned(),
    })
}

fn transport_error(message: &str) -> Result<HttpResponse, HttpError> {
    Err(HttpError {
        message: message.to_owned(),
    })
}

fn api_deps(
    client: MockHttp,
    token: Option<&str>,
    org: Option<&str>,
    default_branch: Option<&str>,
    model: &str,
) -> (BridgeSessionApiDeps, Log) {
    let (on_debug, log) = debug_sink();
    let token = token.map(str::to_owned);
    let org = org.map(str::to_owned);
    let branch = default_branch.map(str::to_owned);
    let model = model.to_owned();
    (
        BridgeSessionApiDeps {
            client: Arc::new(client),
            access_token: Arc::new(move || token.clone()),
            organization_uuid: Arc::new(move || org.clone()),
            base_api_url: DEFAULT_BASE_API_URL.to_owned(),
            default_branch: Arc::new(move || branch.clone()),
            main_loop_model: Arc::new(move || model.clone()),
            cse_shim_enabled: true,
            on_debug,
        },
        log,
    )
}

fn create_args() -> CreateBridgeSessionArgs {
    CreateBridgeSessionArgs {
        environment_id: "env1".to_owned(),
        title: None,
        events: Vec::new(),
        git_repo_url: None,
        branch: "main".to_owned(),
        signal: None,
        base_url: None,
        get_access_token: None,
        permission_mode: None,
    }
}

#[test]
fn create_session_posts_the_legacy_body_and_headers() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s1"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org-1"), None, "m1");
    let mut args = create_args();
    args.title = Some("T".to_owned());
    args.events = vec![SessionEvent {
        kind: "event".to_owned(),
        data: json!({"x": 1}),
    }];
    args.permission_mode = Some("acceptEdits".to_owned());
    args.signal = Some(Arc::new(AtomicBool::new(false)));

    assert_eq!(create_bridge_session(&deps, &args), Some("s1".to_owned()));

    let requests = http.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://api.anthropic.com/v1/sessions");
    assert_eq!(request.timeout_ms, None);
    assert!(request.abort_signal.is_some());
    assert_eq!(
        request.body.as_deref(),
        Some(
            r#"{"title":"T","events":[{"type":"event","data":{"x":1}}],"session_context":{"sources":[],"outcomes":[],"model":"m1"},"environment_id":"env1","source":"remote-control","permission_mode":"acceptEdits"}"#
        )
    );
    assert_eq!(
        request.headers.get("Authorization").map(String::as_str),
        Some("Bearer tok")
    );
    assert_eq!(
        request.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        request.headers.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );
    assert_eq!(
        request.headers.get("anthropic-beta").map(String::as_str),
        Some(CCR_BYOC_BETA)
    );
    assert_eq!(
        request
            .headers
            .get("x-organization-uuid")
            .map(String::as_str),
        Some("org-1")
    );
}

#[test]
fn create_session_accepts_200_and_omits_absent_optionals() {
    let http = MockHttp::new(vec![ok(200, r#"{"id":"s2"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    assert_eq!(
        create_bridge_session(&deps, &create_args()),
        Some("s2".to_owned())
    );
    assert_eq!(
        http.requests()[0].body.as_deref(),
        Some(
            r#"{"events":[],"session_context":{"sources":[],"outcomes":[],"model":"m"},"environment_id":"env1","source":"remote-control"}"#
        )
    );
}

#[test]
fn create_session_base_url_override_and_empty_permission_mode() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let mut args = create_args();
    args.base_url = Some("http://localhost:9".to_owned());
    args.permission_mode = Some(String::new());
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    let requests = http.requests();
    assert_eq!(requests[0].url, "http://localhost:9/v1/sessions");
    assert!(
        !requests[0]
            .body
            .as_deref()
            .unwrap()
            .contains("permission_mode")
    );
}

#[test]
fn create_session_uses_per_call_token_getter_first() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("fallback"), Some("org"), None, "m");
    let mut args = create_args();
    args.get_access_token = Some(Arc::new(|| Some("call".to_owned())));
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    assert_eq!(
        http.requests()[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer call")
    );
}

#[test]
fn create_session_falls_back_when_per_call_getter_returns_none() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("fallback"), Some("org"), None, "m");
    let mut args = create_args();
    args.get_access_token = Some(Arc::new(|| None));
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    assert_eq!(
        http.requests()[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer fallback")
    );
}

#[test]
fn create_session_no_token_or_org_makes_no_request() {
    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), None, Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] No access token for session creation".to_owned()]
    );
    assert!(http.requests().is_empty());

    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), Some(""), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] No org UUID for session creation".to_owned()]
    );
    assert!(http.requests().is_empty());
}

#[test]
fn create_session_4xx_logs_first_error_detail() {
    let http = MockHttp::new(vec![ok(404, r#"{"message":"nope"}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] Session creation failed with status 404: nope".to_owned()]
    );
}

#[test]
fn create_session_4xx_uses_error_message_object() {
    let http = MockHttp::new(vec![ok(400, r#"{"error":{"message":"bad"}}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] Session creation failed with status 400: bad".to_owned()]
    );
}

#[test]
fn create_session_4xx_with_empty_detail_omits_colon() {
    let http = MockHttp::new(vec![ok(403, r#"{"message":""}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] Session creation failed with status 403".to_owned()]
    );
}

#[test]
fn create_session_5xx_is_a_request_failure() {
    let http = MockHttp::new(vec![ok(500, "{}")]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Session creation request failed: Request failed with status code 500"
                .to_owned()
        ]
    );
}

#[test]
fn create_session_transport_error_is_a_request_failure() {
    let http = MockHttp::new(vec![transport_error("conn refused")]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(create_bridge_session(&deps, &create_args()), None);
    assert_eq!(
        logged(&log),
        vec!["[bridge] Session creation request failed: conn refused".to_owned()]
    );
}

#[test]
fn create_session_requires_a_string_id() {
    for body in [r#"{}"#, r#"{"id":1}"#, r#"[]"#, "not json"] {
        let http = MockHttp::new(vec![ok(201, body)]);
        let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
        assert_eq!(create_bridge_session(&deps, &create_args()), None, "{body}");
        assert_eq!(
            logged(&log),
            vec!["[bridge] No session ID in response".to_owned()],
            "{body}"
        );
    }
}

#[test]
fn create_session_returns_an_empty_string_id_verbatim() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":""}"#)]);
    let (deps, _) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(
        create_bridge_session(&deps, &create_args()),
        Some(String::new())
    );
}

#[test]
fn create_session_builds_git_source_and_outcome_from_a_remote() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let mut args = create_args();
    args.git_repo_url = Some("https://github.com/acme/repo.git".to_owned());
    args.branch = "dev".to_owned();
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));

    let body: Value = serde_json::from_str(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["session_context"],
        json!({
            "sources": [{
                "type": "git_repository",
                "url": "https://github.com/acme/repo",
                "revision": "dev"
            }],
            "outcomes": [{
                "type": "git_repository",
                "git_info": {
                    "type": "github",
                    "repo": "acme/repo",
                    "branches": ["claude/dev"]
                }
            }],
            "model": "m"
        })
    );
}

#[test]
fn create_session_empty_branch_uses_default_branch_but_task_label() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(
        http.clone(),
        Some("tok"),
        Some("org"),
        Some("main-default"),
        "m",
    );
    let mut args = create_args();
    args.git_repo_url = Some("git@github.com:acme/repo.git".to_owned());
    args.branch = String::new();
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    let body: Value = serde_json::from_str(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["session_context"]["sources"][0]["revision"],
        "main-default"
    );
    assert_eq!(
        body["session_context"]["outcomes"][0]["git_info"]["branches"],
        json!(["claude/task"])
    );
}

#[test]
fn create_session_owner_repo_fallback_uses_github_url() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let mut args = create_args();
    args.git_repo_url = Some("acme/repo".to_owned());
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    let body: Value = serde_json::from_str(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["session_context"]["sources"][0]["url"],
        "https://github.com/acme/repo"
    );
    assert_eq!(
        body["session_context"]["outcomes"][0]["git_info"]["repo"],
        "acme/repo"
    );
}

#[test]
fn create_session_preserves_ghe_host_in_source_url() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let mut args = create_args();
    args.git_repo_url = Some("https://ghe.corp.example/acme/repo".to_owned());
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    let body: Value = serde_json::from_str(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["session_context"]["sources"][0]["url"],
        "https://ghe.corp.example/acme/repo"
    );
    assert_eq!(
        body["session_context"]["outcomes"][0]["git_info"]["type"],
        "github"
    );
}

#[test]
fn create_session_unparseable_git_repo_logs_and_uses_empty_arrays() {
    let http = MockHttp::new(vec![ok(201, r#"{"id":"s"}"#)]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let mut args = create_args();
    args.git_repo_url = Some("not a repo".to_owned());
    assert_eq!(create_bridge_session(&deps, &args), Some("s".to_owned()));
    let body: Value = serde_json::from_str(http.requests()[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["session_context"]["sources"], json!([]));
    assert_eq!(body["session_context"]["outcomes"], json!([]));
    assert_eq!(
        logged(&log),
        vec!["Could not parse repository from: not a repo".to_owned()]
    );
}

// ── getBridgeSession ───────────────────────────────────────────────────────

#[test]
fn get_session_returns_info_and_uses_org_headers() {
    let http = MockHttp::new(vec![ok(
        200,
        r#"{"environment_id":"env9","title":"T","extra":1}"#,
    )]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let info = get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).unwrap();
    assert_eq!(info.environment_id.as_deref(), Some("env9"));
    assert_eq!(info.title.as_deref(), Some("T"));
    let requests = http.requests();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].url, "https://api.anthropic.com/v1/sessions/sid");
    assert_eq!(requests[0].timeout_ms, Some(10_000));
    assert_eq!(
        requests[0]
            .headers
            .get("anthropic-beta")
            .map(String::as_str),
        Some(CCR_BYOC_BETA)
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge] Fetching session sid".to_owned()]
    );
}

#[test]
fn get_session_4xx_logs_detail_and_returns_none() {
    let http = MockHttp::new(vec![ok(404, r#"{"message":"gone"}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(
        get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()),
        None
    );
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Fetching session sid".to_owned(),
            "[bridge] Session fetch failed with status 404: gone".to_owned(),
        ]
    );
}

#[test]
fn get_session_5xx_is_a_request_failure() {
    let http = MockHttp::new(vec![ok(503, "{}")]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(
        get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()),
        None
    );
    assert!(logged(&log).contains(
        &"[bridge] Session fetch request failed: Request failed with status code 503".to_owned()
    ));
}

#[test]
fn get_session_no_token_or_org_returns_none_without_a_request() {
    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), None, Some("org"), None, "m");
    assert_eq!(
        get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()),
        None
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge] No access token for session fetch".to_owned()]
    );

    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), None, None, "m");
    assert_eq!(
        get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()),
        None
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge] No org UUID for session fetch".to_owned()]
    );
    assert!(http.requests().is_empty());
}

#[test]
fn get_session_non_object_200_body_returns_none() {
    let http = MockHttp::new(vec![ok(200, "[]")]);
    let (deps, _) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert_eq!(
        get_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()),
        None
    );
}

// ── archiveBridgeSession ───────────────────────────────────────────────────

#[test]
fn archive_session_success_and_default_timeout() {
    let http = MockHttp::new(vec![ok(200, "{}")]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    assert!(archive_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).is_ok());
    let requests = http.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(
        requests[0].url,
        "https://api.anthropic.com/v1/sessions/sid/archive"
    );
    assert_eq!(requests[0].body.as_deref(), Some("{}"));
    assert_eq!(requests[0].timeout_ms, Some(10_000));
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Archiving session sid".to_owned(),
            "[bridge] Session sid archived successfully".to_owned(),
        ]
    );
}

#[test]
fn archive_session_honors_timeout_override() {
    let http = MockHttp::new(vec![ok(200, "{}")]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    let opts = BridgeSessionRequestOpts {
        timeout_ms: Some(55),
        ..Default::default()
    };
    assert!(archive_bridge_session("sid", &deps, &opts).is_ok());
    assert_eq!(http.requests()[0].timeout_ms, Some(55));
}

#[test]
fn archive_session_4xx_logs_failure_but_returns_ok() {
    let http = MockHttp::new(vec![ok(409, r#"{"message":"already archived"}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    assert!(archive_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).is_ok());
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Archiving session sid".to_owned(),
            "[bridge] Session archive failed with status 409: already archived".to_owned(),
        ]
    );
}

#[test]
fn archive_session_5xx_and_transport_errors_are_returned() {
    let http = MockHttp::new(vec![ok(500, "{}")]);
    let (deps, _) = api_deps(http, Some("tok"), Some("org"), None, "m");
    let error =
        archive_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).unwrap_err();
    assert_eq!(error.message, "Request failed with status code 500");

    let http = MockHttp::new(vec![transport_error("timeout")]);
    let (deps, _) = api_deps(http, Some("tok"), Some("org"), None, "m");
    let error =
        archive_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).unwrap_err();
    assert_eq!(error.message, "timeout");
}

#[test]
fn archive_session_without_token_or_org_is_a_quiet_ok() {
    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), None, Some("org"), None, "m");
    assert!(archive_bridge_session("sid", &deps, &BridgeSessionRequestOpts::default()).is_ok());
    assert_eq!(
        logged(&log),
        vec!["[bridge] No access token for session archive".to_owned()]
    );
    assert!(http.requests().is_empty());
}

// ── updateBridgeSessionTitle ───────────────────────────────────────────────

#[test]
fn title_update_retags_cse_to_session_and_patches() {
    let http = MockHttp::new(vec![ok(200, "{}")]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    update_bridge_session_title(
        "cse_abc",
        "New title",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    let requests = http.requests();
    assert_eq!(requests[0].method, "PATCH");
    assert_eq!(
        requests[0].url,
        "https://api.anthropic.com/v1/sessions/session_abc"
    );
    assert_eq!(
        requests[0].body.as_deref(),
        Some(r#"{"title":"New title"}"#)
    );
    assert_eq!(requests[0].timeout_ms, Some(10_000));
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Updating session title: session_abc → New title".to_owned(),
            "[bridge] Session title updated successfully".to_owned(),
        ]
    );
}

#[test]
fn title_update_shim_disabled_leaves_cse_id_alone() {
    let http = MockHttp::new(vec![ok(200, "{}")]);
    let (mut deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    deps.cse_shim_enabled = false;
    update_bridge_session_title("cse_abc", "T", &deps, &BridgeSessionRequestOpts::default());
    assert_eq!(
        http.requests()[0].url,
        "https://api.anthropic.com/v1/sessions/cse_abc"
    );
}

#[test]
fn title_update_non_cse_id_is_unchanged() {
    let http = MockHttp::new(vec![ok(200, "{}")]);
    let (deps, _) = api_deps(http.clone(), Some("tok"), Some("org"), None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert_eq!(
        http.requests()[0].url,
        "https://api.anthropic.com/v1/sessions/session_abc"
    );
}

#[test]
fn title_update_4xx_logs_failure_without_erroring() {
    let http = MockHttp::new(vec![ok(404, r#"{"message":"missing"}"#)]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert_eq!(
        logged(&log),
        vec![
            "[bridge] Updating session title: session_abc → T".to_owned(),
            "[bridge] Session title update failed with status 404: missing".to_owned(),
        ]
    );
}

#[test]
fn title_update_5xx_and_transport_errors_are_swallowed_into_debug() {
    let http = MockHttp::new(vec![ok(500, "{}")]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert!(
        logged(&log).contains(
            &"[bridge] Session title update request failed: Request failed with status code 500"
                .to_owned()
        )
    );

    let http = MockHttp::new(vec![transport_error("offline")]);
    let (deps, log) = api_deps(http, Some("tok"), Some("org"), None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert!(
        logged(&log).contains(&"[bridge] Session title update request failed: offline".to_owned())
    );
}

#[test]
fn title_update_without_token_or_org_makes_no_request() {
    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), None, Some("org"), None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge] No access token for session title update".to_owned()]
    );
    assert!(http.requests().is_empty());

    let http = MockHttp::new(vec![]);
    let (deps, log) = api_deps(http.clone(), Some("tok"), None, None, "m");
    update_bridge_session_title(
        "session_abc",
        "T",
        &deps,
        &BridgeSessionRequestOpts::default(),
    );
    assert_eq!(
        logged(&log),
        vec!["[bridge] No org UUID for session title update".to_owned()]
    );
    assert!(http.requests().is_empty());
}

// ── repository parsing / session-id compat ─────────────────────────────────

#[test]
fn parse_git_remote_accepts_the_documented_forms() {
    let cases = [
        (
            "https://github.com/acme/repo.git",
            ("github.com", "acme", "repo"),
        ),
        (
            "https://github.com/acme/repo",
            ("github.com", "acme", "repo"),
        ),
        (
            "https://ghe.corp.example/acme/repo",
            ("ghe.corp.example", "acme", "repo"),
        ),
        (
            "https://host.example:8443/acme/repo",
            ("host.example:8443", "acme", "repo"),
        ),
        (
            "ssh://git@host.example/owner/repo",
            ("host.example", "owner", "repo"),
        ),
        (
            "ssh://git@host.example:2222/owner/repo",
            ("host.example", "owner", "repo"),
        ),
        (
            "git://host.example/owner/repo",
            ("host.example", "owner", "repo"),
        ),
        (
            "git@github.com:acme/repo.git",
            ("github.com", "acme", "repo"),
        ),
    ];
    for (input, (host, owner, name)) in cases {
        let parsed = parse_git_remote(input).unwrap_or_else(|| panic!("{input}"));
        assert_eq!(
            (
                parsed.host.as_str(),
                parsed.owner.as_str(),
                parsed.name.as_str()
            ),
            (host, owner, name),
            "{input}"
        );
    }
}

#[test]
fn parse_git_remote_rejects_aliases_and_non_repositories() {
    for input in [
        "git@github.com-work:acme/repo.git",
        "git@host:acme/repo/extra",
        "https://host/owner",
        "not a repo",
        "https://host/owner/repo/extra",
    ] {
        assert!(parse_git_remote(input).is_none(), "{input}");
    }
}

#[test]
fn parse_github_repository_supports_owner_repo_and_rejects_ghe() {
    let (on_debug, log) = debug_sink();
    assert_eq!(
        parse_github_repository("acme/repo.git", on_debug.as_ref()).as_deref(),
        Some("acme/repo")
    );
    assert_eq!(
        parse_github_repository("https://github.com/acme/repo", on_debug.as_ref()).as_deref(),
        Some("acme/repo")
    );
    assert_eq!(
        parse_github_repository("https://ghe.example/acme/repo", on_debug.as_ref()),
        None
    );
    assert_eq!(parse_github_repository("nope", on_debug.as_ref()), None);
    assert_eq!(
        logged(&log),
        vec!["Could not parse repository from: nope".to_owned()]
    );
}

#[test]
fn session_id_compat_retagging() {
    assert_eq!(to_compat_session_id("cse_abc", true), "session_abc");
    assert_eq!(to_compat_session_id("cse_abc", false), "cse_abc");
    assert_eq!(to_compat_session_id("session_abc", true), "session_abc");
    assert_eq!(to_infra_session_id("session_abc"), "cse_abc");
    assert_eq!(to_infra_session_id("cse_abc"), "cse_abc");
}

// ── bounded production stdout/stderr pumps ─────────────────────────────────

#[test]
fn bounded_reader_observes_cap_minus_one_cap_and_cap_plus_one() {
    for (payload_len, accepted) in [
        (MAX_SESSION_ROW_BYTES - 1, true),
        (MAX_SESSION_ROW_BYTES, true),
        (MAX_SESSION_ROW_BYTES + 1, false),
    ] {
        let mut input = vec![b'x'; payload_len];
        input.push(b'\n');
        let mut reader = Cursor::new(input);
        let mut row = Vec::new();

        assert_eq!(
            read_bounded_line(&mut reader, &mut row).unwrap(),
            Some(accepted)
        );
        if accepted {
            assert_eq!(row.len(), payload_len);
            assert!(row.iter().all(|byte| *byte == b'x'));
        } else {
            assert!(row.is_empty(), "oversized row prefix must not be exposed");
        }
        assert_eq!(read_bounded_line(&mut reader, &mut row).unwrap(), None);
    }
}

#[test]
fn bounded_reader_drains_oversize_and_handles_crlf_and_unterminated_eof() {
    let mut input = vec![b'x'; MAX_SESSION_ROW_BYTES + 1];
    input.extend_from_slice(b"\r\nok\r\nlast");
    let mut reader = Cursor::new(input);
    let mut row = Vec::new();

    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(false)
    );
    assert!(row.is_empty());
    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(true)
    );
    assert_eq!(row, b"ok");
    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(true)
    );
    assert_eq!(row, b"last");
    assert_eq!(read_bounded_line(&mut reader, &mut row).unwrap(), None);

    // The cap excludes CR only when it is part of a CRLF delimiter.
    let mut exact_crlf = vec![b'z'; MAX_SESSION_ROW_BYTES];
    exact_crlf.extend_from_slice(b"\r\n");
    let mut reader = Cursor::new(exact_crlf);
    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(true)
    );
    assert_eq!(row.len(), MAX_SESSION_ROW_BYTES);

    // A final row without LF is still delivered if it is within the cap.
    let mut reader = Cursor::new(vec![b'e'; MAX_SESSION_ROW_BYTES]);
    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(true)
    );
    assert_eq!(row.len(), MAX_SESSION_ROW_BYTES);
    assert_eq!(read_bounded_line(&mut reader, &mut row).unwrap(), None);

    let mut reader = Cursor::new(vec![b'e'; MAX_SESSION_ROW_BYTES + 1]);
    assert_eq!(
        read_bounded_line(&mut reader, &mut row).unwrap(),
        Some(false)
    );
    assert!(row.is_empty());
}

#[test]
fn stdout_pump_skips_oversize_and_invalid_utf8_rows_without_losing_next_row() {
    let (on_debug, log) = debug_sink();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let callback_sink = Arc::clone(&seen);
    let mut config = machine_config();
    config.on_debug = on_debug;
    config.on_first_user_message = Some(Arc::new(move |text| {
        callback_sink.lock().unwrap().push(text.to_owned());
    }));
    let machine = Arc::new(Mutex::new(SessionMachine::new(
        config,
        Arc::new(DoneLatch::new()),
    )));

    let prefix = br#"{"type":"user","message":{"content":""#;
    let suffix = b"\"}}";
    let content_len = MAX_SESSION_ROW_BYTES - prefix.len() - suffix.len();
    let mut input = Vec::with_capacity(MAX_SESSION_ROW_BYTES + 64);
    input.extend_from_slice(prefix);
    input.resize(prefix.len() + content_len, b'a');
    input.extend_from_slice(suffix);
    assert_eq!(input.len(), MAX_SESSION_ROW_BYTES);
    input.extend_from_slice(b"x\r\n"); // would be valid JSON if truncated at the cap
    input.extend_from_slice(b"\xff\n"); // malformed UTF-8 must be skipped safely
    input.extend_from_slice(br#"{"type":"user","message":{"content":"after"}}"#);
    input.extend_from_slice(b"\r\n");

    pump_lines(Cursor::new(input), Arc::clone(&machine), true);

    assert_eq!(*seen.lock().unwrap(), vec!["after".to_owned()]);
    let messages = logged(&log);
    assert!(
        messages
            .iter()
            .any(|message| { message.contains("stdout row exceeded 1048576-byte limit; skipped") })
    );
    assert!(
        messages
            .iter()
            .any(|message| { message.contains("stdout row contained invalid UTF-8; skipped") })
    );
}

#[test]
fn stderr_pump_history_contains_only_bounded_complete_rows() {
    let machine = Arc::new(Mutex::new(SessionMachine::new(
        machine_config(),
        Arc::new(DoneLatch::new()),
    )));
    let mut input = vec![b's'; MAX_SESSION_ROW_BYTES + 1];
    input.extend_from_slice(b"\n\xff\r\nfine\r\nlast");

    pump_lines(Cursor::new(input), Arc::clone(&machine), false);

    let history = lock(&machine).last_stderr();
    assert_eq!(
        history,
        vec![
            "stderr row exceeded 1048576-byte limit; skipped".to_owned(),
            "stderr row contained invalid UTF-8; skipped".to_owned(),
            "fine".to_owned(),
            "last".to_owned(),
        ]
    );
    assert!(history.iter().all(|row| row.len() <= MAX_SESSION_ROW_BYTES));
}
