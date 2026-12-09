//! Wire-protocol verification for the CodeNess Rust CLI.
//!
//! This file used to hold 42 `#[test]`s that never referenced the implementation: each
//! built a literal `json!` document and asserted that literal back to itself, so no change
//! to `rust/` could fail any of them. They are replaced here by tests that spawn the real
//! binary against a local mock Messages endpoint and assert on the bytes it puts on the
//! wire plus the result it prints.
//!
//! Why a mock and not `use codeness::…`: `Cargo.toml` declares a `[[bin]]` and no `[lib]`,
//! so an integration target in `tests/` cannot import the crate. The only honest seams
//! from out here are argv, stdin, stdout, exit status, and the request body.
//!
//! Red tests are bugs, not flakiness; `#[ignore]`d tests are modelled gaps that assert the
//! spec rather than the current behaviour. Both carry the measurement that justifies them.

use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

/// One served reply: HTTP status, content type, body.
struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
    headers: Vec<(&'static str, &'static str)>,
}

impl Reply {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            body: body.into(),
            headers: vec![],
        }
    }
    fn error(status: u16, kind: &str, message: &str) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: json!({"type": "error",
                         "error": {"type": kind, "message": message}})
            .to_string(),
            // No `x-should-retry` by default: adding one here would override the status
            // classification, so a "400 is not retried" test would silently become a
            // "server demanded a retry" test. Opt in with `.with_header(..)` where that is
            // the behaviour under test.
            headers: vec![],
        }
    }
    fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }
    fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            body: body.into(),
            headers: vec![],
        }
    }
}

/// A captured request: request line, headers lower-cased, and the parsed body.
#[derive(Debug, Clone)]
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Serve `replies` in order on an ephemeral port, capturing every request.
///
/// Shape copied from `tests/cli_fixture.rs:12-72`, extended to also capture the request
/// headers and the request line, because the auth/version/endpoint pins need them. Ephemeral
/// bind is mandatory, not tidiness: `scripts/mock-provider.py`'s default port 8787 was
/// already in use by another lane when these were written, and a fixed port would let one
/// test read another's request.
fn mock(
    replies: Vec<Reply>,
) -> (
    String,
    mpsc::Receiver<Vec<Captured>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock binds an ephemeral port");
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        for reply in replies {
            let deadline = Instant::now() + Duration::from_secs(25);
            let (mut socket, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock accept: {error}"),
                }
            };
            let (head, body_json) = read_request(&mut socket);
            captured.push(parse_captured(&head, &body_json));
            write_reply(&mut socket, &reply);
        }
        let _ = sender.send(captured);
    });
    (address, receiver, handle)
}

/// A mock that answers EVERY request with the matching entry, repeating the last entry once
/// the list runs out, and stops when the test drops the returned guard.
///
/// Needed for the retry tests. With a finite canned list the mock closes its listener after
/// the last reply, so a client that wrongly retried would hit connection-refused and the
/// capture would still show one request — the assertion could not fail. A repeating endpoint
/// makes the captured request count a real measurement of the retry policy.
fn forever_mock(
    replies: Vec<Reply>,
) -> (
    String,
    mpsc::Sender<()>,
    mpsc::Receiver<Vec<Captured>>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock binds an ephemeral port");
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut captured = Vec::new();
        let mut index = 0usize;
        loop {
            match stop_rx.try_recv() {
                // Explicit stop, or the guard was dropped — both mean "finish now". The
                // disconnect arm matters: without it the thread would spin after `drop`.
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match listener.accept() {
                Ok((mut socket, _)) => {
                    let reply = &replies[index.min(replies.len() - 1)];
                    index += 1;
                    let (head, body_json) = read_request(&mut socket);
                    captured.push(parse_captured(&head, &body_json));
                    write_reply(&mut socket, reply);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("mock accept: {error}"),
            }
        }
        let _ = sender.send(captured);
    });
    (address, stop_tx, receiver, handle)
}

/// Read one HTTP request off the socket; returns the raw header block and the body text.
///
/// The blocking flip belongs here, not in the callers: on Windows an accepted socket
/// inherits the non-blocking mode of the listening socket, so a `read` straight after
/// `accept` returns WSAEWOULDBLOCK (os error 10035) rather than blocking. Setting it here
/// means no mock variant can forget to.
fn read_request(socket: &mut std::net::TcpStream) -> (String, String) {
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut data = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let count = socket.read(&mut chunk).expect("mock reads the request");
        assert!(count > 0, "request ended before headers were complete");
        data.extend_from_slice(&chunk[..count]);
        if let Some(at) = data.windows(4).position(|part| part == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let length: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while data.len() < header_end + length {
        let count = socket.read(&mut chunk).expect("mock reads the body");
        assert!(count > 0, "request body truncated mid-read");
        data.extend_from_slice(&chunk[..count]);
    }
    (
        head,
        String::from_utf8_lossy(&data[header_end..header_end + length]).to_string(),
    )
}

fn parse_captured(head: &str, body_json: &str) -> Captured {
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let body = serde_json::from_str(body_json).unwrap_or_else(|error| {
        panic!("the CLI sent a body that is not valid JSON ({error}): {body_json:.300}")
    });
    Captured {
        request_line,
        headers,
        body,
    }
}

fn write_reply(socket: &mut std::net::TcpStream, reply: &Reply) {
    let payload = reply.body.as_bytes();
    write!(
        socket,
        "HTTP/1.1 {} Mocked\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.content_type,
        payload.len()
    )
    .unwrap();
    for (name, value) in &reply.headers {
        write!(socket, "{name}: {value}\r\n").unwrap();
    }
    write!(socket, "\r\n").unwrap();
    socket.write_all(payload).unwrap();
    socket.flush().unwrap();
    let _ = socket.shutdown(std::net::Shutdown::Both);
}

/// The canned assistant turn the mock answers with; the numbers are deliberately odd
/// so a copy/paste from another test's expectation would not accidentally match.
fn ok_message(text: &str) -> Value {
    json!({
        "id": "msg_lane3", "type": "message", "role": "assistant", "model": "lane3-model",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 7, "output_tokens": 3}
    })
}

fn take(receiver: mpsc::Receiver<Vec<Captured>>) -> Vec<Captured> {
    receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("the mock never received a request from the CLI")
}

/// Run the real binary. Caller holds the tempdirs so paths stay valid for the call.
fn cli(
    work_dir: &std::path::Path,
    config_dir: &std::path::Path,
    base_url: &str,
    args: &[&str],
) -> std::process::Output {
    cli_with(work_dir, config_dir, base_url, &[], args)
}

/// [`cli`] with extra environment variables, for the tests that exercise a knob
/// (`CODENESS_MAX_RETRIES`) rather than a flag.
fn cli_with(
    work_dir: &std::path::Path,
    config_dir: &std::path::Path,
    base_url: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command
        .current_dir(work_dir)
        // A private config dir keeps the run off the operator's real ~/.codeness.
        .env("CODENESS_CONFIG_DIR", config_dir)
        .env("CODENESS_API_KEY", "lane3-fixture-key")
        // The prompt-cache gate flips the `system` shape (see the tests below), and the
        // parent environment of a test run may or may not set it. Pin it explicitly so
        // these assertions do not depend on who launched cargo.
        .env("DISABLE_PROMPT_CACHING", "0")
        // `rust/context.rs:32` suppresses injected meta-context under NODE_ENV=test; an
        // inherited value would silently change the message shape these tests read.
        .env_remove("NODE_ENV")
        // Belt and braces on the retry budget: an inherited value from a developer or CI
        // shell would change how many requests a failing path makes. `CLAUDE_CODE_MAX_RETRIES`
        // is removed rather than set because it takes precedence over the native name
        // (`rust/api.rs:1571-1588`), so leaving it in place would silently win.
        .env_remove("CLAUDE_CODE_MAX_RETRIES")
        .env("CODENESS_MAX_RETRIES", "0")
        // Containment under BOTH names. `applyPersistedCustomApiEndpointEnv`
        // (src/utils/managedEnv.ts:204-214) DELETES `ANTHROPIC_BASE_URL` from the
        // process env before provider resolution, so this file's original guard is
        // not enough on its own: a run that loses it falls through to
        // api.anthropic.com and sends the fixture prompt to the real service.
        // `CODENESS_BASE_URL` is a separate resolver input
        // (`rust/config.rs:430-435`) and is not in the delete trio
        // (`PERSISTED_PROVIDER_ENV_VARS`, `rust/config.rs:1738`), so it survives.
        // Set before the existing call because `.env` consumes a `String`.
        .env("CODENESS_BASE_URL", base_url)
        .env("ANTHROPIC_BASE_URL", base_url)
        .args([
            "--api-format",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--output-format",
            "json",
            "--no-session-persistence",
        ]);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command
        .args(args)
        .output()
        .expect("the codeness binary runs")
}

/// `--tools ""` is the documented "no tools at all" switch (see `--help`), so a test that
/// wants a tool-free request must use it rather than omit the flag.
fn stdout_json(output: &std::process::Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("stdout was not one JSON document ({error}): {text:.400}"))
}

// ---------------------------------------------------------------------------------------
// Request shape
// ---------------------------------------------------------------------------------------

#[test]
fn request_targets_the_messages_endpoint_with_the_pinned_auth_headers() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert_eq!(requests.len(), 1, "one prompt is one request");

    let request = &requests[0];
    // The endpoint decides whether the request lands at all; `count_tokens` shares this
    // path prefix, so pin the exact target rather than "starts with /v1".
    assert!(
        request.request_line.starts_with("POST /v1/messages"),
        "request line was {:?}",
        request.request_line
    );
    assert_eq!(
        request.header("anthropic-version"),
        Some("2023-06-01"),
        "anthropic-version header"
    );
    assert_eq!(
        request.header("x-api-key"),
        Some("lane3-fixture-key"),
        "the configured key must be sent as x-api-key"
    );
    assert_eq!(
        request.header("content-type"),
        Some("application/json"),
        "a Messages request body is JSON"
    );
    assert!(
        request
            .header("user-agent")
            .is_some_and(|ua| ua.contains("claude-cli/")),
        "user-agent was {:?}",
        request.header("user-agent")
    );
}

#[test]
fn body_is_an_anthropic_messages_body_not_a_chat_completions_one() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;

    assert_eq!(
        body["model"], "claude-opus-5",
        "the --model value is sent verbatim"
    );
    assert!(
        body["max_tokens"].as_u64().is_some_and(|v| v > 0),
        "max_tokens must be a positive integer, got {}",
        body["max_tokens"]
    );
    assert!(body["messages"].is_array(), "messages must be an array");
    // A Chat-Completions body reaching an Anthropic endpoint is the failure this guards:
    // `max_tokens` would be `max_completion_tokens` and `messages` would carry `system`.
    for foreign in ["max_completion_tokens", "prompt", "completion", "input"] {
        assert!(
            body.get(foreign).is_none(),
            "{foreign} is not a Messages field but was sent: {}",
            body_text(body)
        );
    }
    for message in body["messages"].as_array().unwrap() {
        assert!(
            message["role"] != "system",
            "the system prompt belongs in the `system` parameter, not in messages[]: {message}"
        );
    }
}

fn body_text(body: &Value) -> String {
    brief(body)
}

/// A request body in these tests is routinely 50 KB+ (the system prompt alone is ~30 KB),
/// and dumping one into a panic message produced a 51 KB test failure during development.
/// Failure output is for reading, so keep the shape and cut the payload.
fn brief(body: &Value) -> String {
    const LIMIT: usize = 700;
    let keys: Vec<&String> = body
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    let text = format!("keys={keys:?} {body}");
    if text.len() > LIMIT {
        let mut end = LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}… ({} bytes total)", &text[..end], text.len())
    } else {
        text
    }
}

#[test]
fn the_prompt_is_sent_once_and_never_folded_into_the_system_prompt() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let prompt = "lane3-unique-prompt-token-7f3a";
    let output = cli(work.path(), config.path(), &url, &["-p", prompt]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;

    let occurrences = |needle: &str, haystacks: Vec<String>| {
        haystacks
            .into_iter()
            .filter(|text| text.contains(needle))
            .count()
    };
    let user_blocks: Vec<String> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().unwrap().to_vec())
        .filter(|block| block["type"] == "text")
        .map(|block| block["text"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        occurrences(prompt, user_blocks.clone()),
        1,
        "the prompt must appear in exactly one user text block; user blocks were {user_blocks:?}"
    );

    let system_text = match &body["system"] {
        Value::String(text) => vec![text.clone()],
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| block["text"].as_str().unwrap_or_default().to_owned())
            .collect(),
        Value::Null => vec![],
        other => panic!("unexpected system shape: {other}"),
    };
    assert!(
        occurrences(prompt, system_text.clone()) == 0,
        "the user prompt leaked into the system prompt: {system_text:?}"
    );
}

#[test]
fn tool_definitions_are_encoded_as_name_description_input_schema() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &["-p", "ping", "--tools", "Read"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;

    let tools = body["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("`tools` must be an array, was {}", body["tools"]));
    assert_eq!(
        tools.len(),
        1,
        "--tools Read restricts the pool to Read: {tools:?}"
    );
    let read = &tools[0];
    assert_eq!(read["name"], "Read", "tool name on the wire");
    assert!(
        read["description"].is_string(),
        "a tool definition needs a description: {read}"
    );
    // The Messages API calls the schema `input_schema`; `parameters` is the OpenAI name.
    // Sending the wrong key here is a silent tool-less turn, not a 400.
    assert!(
        read["input_schema"].is_object(),
        "the schema must be sent as `input_schema`, not `parameters`: {read}"
    );
    assert!(
        read.get("parameters").is_none(),
        "an OpenAI-shaped `parameters` key leaked into an Anthropic tool definition: {read}"
    );
    assert_eq!(
        read["input_schema"]["type"], "object",
        "a tool input schema is an object schema: {}",
        read["input_schema"]
    );
}

#[test]
fn default_prompt_guidance_matches_the_permission_filtered_tool_list() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![
        Reply::json(ok_message("pong").to_string()),
        Reply::json(ok_message("pong").to_string()),
        Reply::json(ok_message("pong").to_string()),
    ]);

    let available = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        available.status.success(),
        "{}",
        String::from_utf8_lossy(&available.stderr)
    );
    let cli_denied = cli(
        work.path(),
        config.path(),
        &url,
        &["-p", "ping", "--disallowed-tools", "Agent"],
    );
    assert!(
        cli_denied.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_denied.stderr)
    );

    std::fs::write(
        config.path().join("settings.json"),
        json!({"permissions": {"deny": ["Agent"]}}).to_string(),
    )
    .unwrap();
    let settings_denied = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        settings_denied.status.success(),
        "{}",
        String::from_utf8_lossy(&settings_denied.stderr)
    );

    let requests = take(rx);
    handle.join().unwrap();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        let tools = request.body["tools"].as_array().unwrap();
        let has_agent = tools.iter().any(|tool| tool["name"] == "Agent");
        let system_text = match &request.body["system"] {
            Value::String(text) => text.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            other => panic!("unexpected system prompt shape: {other}"),
        };
        let has_agent_guidance = system_text.contains("Use the Agent tool with specialized agents");

        match index {
            0 => {
                assert!(has_agent, "baseline request should advertise Agent");
                assert!(has_agent_guidance, "baseline prompt should describe Agent");
            }
            1 | 2 => {
                assert!(!has_agent, "denied Agent must be absent from tools");
                assert!(
                    !has_agent_guidance,
                    "prompt must not recommend a denied tool: {}",
                    brief(&request.body)
                );
                assert!(!system_text.contains("subagent_type=Explore"));
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn system_param_shape_follows_the_prompt_cache_gate() {
    // Caching on: a block array carrying the first cache breakpoint
    // (`src/services/api/claude.ts:609` — the system prompt is a cached prefix).
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cached = take(rx);
    handle.join().unwrap();
    let cached_system = &cached[0].body["system"];
    assert!(
        cached_system.is_array(),
        "with prompt caching enabled `system` must be a block array, got {cached_system}"
    );
    // Block 0 is the attribution header, which is cache-unmarked by design
    // (`src/constants/system.ts:73-94` → `cacheScope: null` in the split);
    // the first NON-header block carries the breakpoint (`claude.ts:1364-1371`).
    assert!(
        cached_system[0]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("x-anthropic-billing-header")),
        "the attribution header leads every request: {}",
        cached_system[0]
    );
    assert!(
        cached_system[0].get("cache_control").is_none(),
        "the attribution header is never cache-marked: {}",
        cached_system[0]
    );
    assert!(
        cached_system
            .as_array()
            .unwrap()
            .iter()
            .skip(1)
            .any(|block| block.get("cache_control").is_some()),
        "a non-header system block carries the cache breakpoint: {cached_system}"
    );

    // Caching off: the bare string form. Audit row #8 (`rust/providers.rs:827-833`) calls
    // this a divergence from legacy, which sends the array unconditionally; measured here
    // so the claim is evidence rather than a note. See gap_system_param_is_always_a_block_array.
    let config2 = tempfile::tempdir().unwrap();
    let (url2, rx2, handle2) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(work.path())
        .env("CODENESS_CONFIG_DIR", config2.path())
        .env("CODENESS_API_KEY", "lane3-fixture-key")
        .env("DISABLE_PROMPT_CACHING", "1")
        .env_remove("NODE_ENV")
        // See the note at the `cli` helper: `ANTHROPIC_BASE_URL` alone is not
        // containment once the settings.env delete leg is faithful.
        .env("CODENESS_BASE_URL", &url2)
        .env("ANTHROPIC_BASE_URL", &url2)
        .args([
            "--api-format",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--output-format",
            "json",
            "--no-session-persistence",
            "-p",
            "ping",
        ])
        .output()
        .expect("the codeness binary runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let uncached = take(rx2);
    handle2.join().unwrap();
    // FIXED 2026-10-24 (audit row #8): `system` is a block array on BOTH sides of
    // the cache gate. legacy's `buildSystemPromptBlocks`
    // (`src/services/api/claude.ts:3350-3374`) is `.map` over
    // `splitSysPromptPrefix(...)` with no string-returning path; the gate decides
    // whether a block carries `cache_control`, never the parameter's type. This
    // assertion used to pin the port's degradation to a bare string as EVIDENCE
    // of the gap ("the type is a function of a cache gate, which is audit row
    // #8"); with the gap closed it pins the parity instead, and the sibling
    // `gap_system_param_is_a_block_array_even_with_caching_disabled` is
    // un-ignored in the same commit so the array shape is guarded from both
    // directions.
    let uncached_system = &uncached[0].body["system"];
    assert!(
        uncached_system.is_array(),
        "with DISABLE_PROMPT_CACHING=1 `system` must STILL be a block array — the \
         cache gate marks blocks, it never changes their type: {uncached_system}"
    );
    assert!(
        uncached_system
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block.get("cache_control").is_none()),
        "caching off must remove the MARKER, not the block shape: {uncached_system}"
    );
}

#[test]
fn primary_requests_stream_for_every_output_format() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();

    // Re-captured from legacy under Bun in R7 L7-I: even the function named
    // `queryModelWithoutStreaming` calls `anthropic.beta.messages.create` with
    // `stream: true`. `--output-format json` changes client-side rendering, not
    // the provider wire. A permissive mock may still answer this request with a
    // JSON message, which the Rust reader accepts.
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plain = take(rx);
    handle.join().unwrap();
    assert_eq!(
        plain[0].body.get("stream"),
        Some(&json!(true)),
        "legacy's primary query streams even for --output-format json: {}",
        brief(&plain[0].body)
    );

    // Streaming: the SSE frames are canned here, and `stop_reason` is `end_turn` on
    // purpose. A `max_tokens` stop drives the CLI's resume loop, which re-requests — the
    // probe I ran before writing this one made 4 requests for one prompt.
    let stream_body = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_lane3\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"pong\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let (url2, rx2, handle2) = mock(vec![Reply::sse(stream_body)]);
    let streamed = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(work.path())
        .env("CODENESS_CONFIG_DIR", config.path())
        .env("CODENESS_API_KEY", "lane3-fixture-key")
        .env("DISABLE_PROMPT_CACHING", "0")
        .env_remove("NODE_ENV")
        // See the note at the `cli` helper.
        .env("CODENESS_BASE_URL", &url2)
        .env("ANTHROPIC_BASE_URL", &url2)
        .args([
            "--api-format",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--no-session-persistence",
            "--output-format",
            "stream-json",
            "--verbose",
            "-p",
            "ping",
        ])
        .output()
        .expect("the codeness binary runs");
    let requests = take(rx2);
    handle2.join().unwrap();
    assert!(
        streamed.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&streamed.stdout),
        String::from_utf8_lossy(&streamed.stderr)
    );
    assert_eq!(
        requests[0].body.get("stream"),
        Some(&json!(true)),
        "a streaming request must say so: {}",
        body_text(&requests[0].body)
    );
    // And the answer must survive the SSE round trip.
    let text = String::from_utf8_lossy(&streamed.stdout).to_string();
    assert!(
        text.contains("pong"),
        "the streamed text never reached stdout: {text:.500}"
    );
}

// ---------------------------------------------------------------------------------------
// Tool round trip
// ---------------------------------------------------------------------------------------

fn compact_read_turn() -> Value {
    json!({
        "id":"compact_round", "type":"message", "role":"assistant", "model":"lane3",
        "content":[{"type":"tool_use","id":"compact_read","name":"Read","input":{"file_path":"note.txt"}}],
        "stop_reason":"tool_use", "usage":{"input_tokens":5,"output_tokens":2}
    })
}

#[test]
fn in_memory_prompt_too_long_recovery_preserves_the_newest_tool_round() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("note.txt"), "file constraint sentinel").unwrap();
    let (url, rx, handle) = mock(vec![
        Reply::json(compact_read_turn().to_string()),
        Reply::error(
            400,
            "invalid_request_error",
            "prompt is too long: 210000 tokens > 200000 maximum",
        ),
        Reply::json(ok_message("task constraint handoff sentinel").to_string()),
        Reply::json(ok_message("recovered").to_string()),
    ]);
    let output = cli_with(
        work.path(),
        config.path(),
        &url,
        &[("DISABLE_AUTO_COMPACT", "0")],
        &[
            "-p",
            "task constraint sentinel: read note.txt",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
        ],
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        stdout_or_empty(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(requests.len(), 4);
    assert!(
        requests[2]
            .body
            .to_string()
            .contains("task constraint sentinel")
    );
    let recovered = requests[3].body["messages"].as_array().unwrap();
    assert!(recovered.iter().any(|message| {
        message
            .to_string()
            .contains("task constraint handoff sentinel")
    }));
    let blocks: Vec<&Value> = recovered
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .collect();
    assert!(
        blocks
            .iter()
            .any(|block| block["type"] == "tool_use" && block["id"] == "compact_read")
    );
    assert!(blocks.iter().any(|block| {
        block["type"] == "tool_result"
            && block["tool_use_id"] == "compact_read"
            && block["content"]
                .as_str()
                .unwrap()
                .contains("file constraint sentinel")
    }));
}

#[test]
fn a_truncated_compaction_summary_never_becomes_a_continuation_request() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("note.txt"), "file constraint sentinel").unwrap();
    let mut truncated = ok_message("partial handoff must not replace history");
    truncated["stop_reason"] = json!("max_tokens");
    let (url, stop, rx, handle) = forever_mock(vec![
        Reply::json(compact_read_turn().to_string()),
        Reply::error(
            400,
            "invalid_request_error",
            "prompt is too long: 210000 tokens > 200000 maximum",
        ),
        Reply::json(truncated.to_string()),
    ]);
    let output = cli_with(
        work.path(),
        config.path(),
        &url,
        &[("DISABLE_AUTO_COMPACT", "0")],
        &[
            "-p",
            "task constraint sentinel: read note.txt",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
        ],
    );
    let _ = stop.send(());
    let requests = take(rx);
    handle.join().unwrap();
    assert!(
        !output.status.success(),
        "an incomplete summary must not make the run succeed"
    );
    assert_eq!(
        requests.len(),
        3,
        "a truncated handoff must not be replayed: {requests:?}"
    );
    assert!(
        requests[2]
            .body
            .to_string()
            .contains("task constraint sentinel")
    );
}

#[test]
fn a_tool_result_is_paired_to_its_tool_use_by_id_and_sent_as_a_user_message() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("note.txt"), "hello from file\n").unwrap();

    let (url, rx, handle) = mock(vec![
        Reply::json(
            json!({
                "id": "msg_lane3_1", "type": "message", "role": "assistant", "model": "lane3",
                "content": [{"type": "tool_use", "id": "tu_lane3", "name": "Read",
                             "input": {"file_path": "note.txt"}}],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 5, "output_tokens": 2}
            })
            .to_string(),
        ),
        Reply::json(ok_message("done").to_string()),
    ]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &[
            "-p",
            "read note.txt",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
        ],
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert!(
        output.status.success(),
        "the tool loop did not complete: stdout={} stderr={}",
        stdout_or_empty(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(requests.len(), 2, "one tool round trip is two requests");

    let first = &requests[0].body;
    let second = &requests[1].body;

    // The assistant turn is replayed as an assistant message holding the tool_use block.
    let replayed = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap_or_else(|| panic!("the assistant tool_use was never replayed: {second}"));
    let tool_use = replayed["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "tool_use")
        .expect("an assistant message with a tool_use block");
    assert_eq!(
        tool_use["id"], "tu_lane3",
        "the id must survive the replay unchanged"
    );
    assert_eq!(tool_use["name"], "Read");
    assert_eq!(tool_use["input"], json!({"file_path": "note.txt"}));

    // The result goes back as a USER tool_result block carrying that same id. An id that
    // drifts here is the permanent-400 failure audit row #6 describes.
    let tool_result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().unwrap().to_vec())
        .find(|block| block["type"] == "tool_result")
        .unwrap_or_else(|| panic!("no tool_result block was sent back: {second}"));
    assert_eq!(
        tool_result["tool_use_id"], "tu_lane3",
        "the tool_result must reference the tool_use id it answers"
    );
    // Content is `note.txt`'s bytes in legacy's numbered form: the file is
    // `"hello from file\n"`, and addLineNumbers (src/utils/file.ts:290-319,
    // compact `N\tline` default-on at :304-308) splits on /\r?\n/ so the trailing
    // empty line is numbered too. Derived from the spec, and this stays an exact
    // assertion: the pairing under test is the id above, so nothing here is
    // relaxed to accommodate the format change.
    // PROTO-008: legacy's mapper appends the 340-byte cyber-risk reminder to
    // every text-arm Read result on a non-`claude-opus-4-6` model
    // (`FileReadTool.ts:698-702,729-739`). The default model here is a Sonnet,
    // so the shown content is the numbered body plus the reminder; the pairing
    // under test is still the id above.
    assert_eq!(
        tool_result["content"].as_str(),
        Some(concat!(
            "1\thello from file\n2\t",
            "\n\n<system-reminder>\nWhenever you read a file, you should consider ",
            "whether it would be considered malware. You CAN and SHOULD provide ",
            "analysis of malware, what it is doing. But you MUST refuse to improve ",
            "or augment the code. You can still analyze existing code, write ",
            "reports, or answer questions about the code behavior.\n",
            "</system-reminder>\n"
        )),
        "the file contents must be the tool_result content, got {}",
        tool_result["content"]
    );
    // Transcript grows by exactly the assistant turn and the result turn.
    assert_eq!(
        second["messages"].as_array().unwrap().len(),
        first["messages"].as_array().unwrap().len() + 2,
        "the resumed transcript should be the original plus one assistant and one user turn"
    );
}

fn stdout_or_empty(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn a_non_ascii_prompt_reaches_the_wire_byte_for_byte() {
    // The old `test_unicode_in_content` asserted that a Rust string literal contained
    // itself. This one asks whether the prompt survives the trip to the wire, which a
    // lossy conversion (an `from_utf8_lossy` write, a percent-encoding, a non-UTF-8 codepage
    // on Windows) would break. The repo runs on a machine whose console codepage is 936, so
    // this is not hypothetical for this tree.
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    // Mixed scripts plus a non-BMP codepoint and a combining sequence.
    let prompt = "世界 🌍 naïve é 🇯🇵 a\u{301}";
    let output = cli(work.path(), config.path(), &url, &["-p", prompt]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;

    let user_text: Vec<String> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| m["content"].as_array().unwrap().to_vec())
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str().map(str::to_owned))
        .collect();
    assert!(
        user_text.iter().any(|text| text == prompt),
        "the prompt must arrive exactly, not re-encoded. Sent {user_text:?}"
    );
    // Count the codepoints the other way too: a truncating writer would drop the tail.
    let joined = user_text.join("");
    for fragment in ["世界", "🌍", "naïve", "é", "\u{301}"] {
        assert!(
            joined.contains(fragment),
            "{fragment:?} was lost on the way to the wire: {joined}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Response side
// ---------------------------------------------------------------------------------------

#[test]
fn usage_and_stop_reason_from_the_response_are_reported_verbatim() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    let _ = take(rx);
    handle.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = stdout_json(&output);

    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "success");
    assert_eq!(result["is_error"], false);
    assert_eq!(
        result["result"], "pong",
        "the assistant text is reported as the result"
    );
    // These are the mock's numbers; the transport must copy them, not invent them.
    assert_eq!(result["stop_reason"], "end_turn");
    assert_eq!(result["usage"]["input_tokens"], 7);
    assert_eq!(result["usage"]["output_tokens"], 3);
    assert_eq!(
        result["modelUsage"]["claude-opus-5"]["inputTokens"], 7,
        "per-model usage must aggregate the same response usage"
    );
    assert_eq!(result["modelUsage"]["claude-opus-5"]["outputTokens"], 3);
}

#[test]
fn a_client_error_status_is_not_retried_and_surfaces_in_the_result() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, stop, rx, handle) = forever_mock(vec![Reply::error(
        400,
        "invalid_request_error",
        "lane3 injected 400",
    )]);
    let output = cli_with(
        work.path(),
        config.path(),
        &url,
        &[("CODENESS_MAX_RETRIES", "3")],
        &["-p", "ping"],
    );
    // Order matters: the CLI has already exited by here, so stopping the endpoint cannot
    // turn a retry into a spurious connection error.
    drop(stop);
    let requests = take(rx);
    handle.join().unwrap();

    // 400 is not retryable (`rust/api.rs:1554` `is_retryable_status`). Retrying a 400 burns
    // the whole retry budget on a request that cannot succeed — measured on an earlier
    // probe of this file, a failing path cost 174 seconds across 11 attempts. The endpoint
    // repeats its answer for every request, so this count is the retry policy itself.
    assert_eq!(requests.len(), 1, "a 400 must not be retried");
    assert!(
        !output.status.success(),
        "a failed provider request must not exit zero"
    );
    let result = stdout_json(&output);
    assert_eq!(result["is_error"], true);
    let text = result.to_string();
    assert!(
        text.contains("400") && text.contains("lane3 injected 400"),
        "the status and the server's own message should reach the user: {text}"
    );
}

#[test]
fn an_explicit_no_retry_directive_overrides_a_retryable_status() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    // 429 IS retryable; `x-should-retry: false` is the server overruling that
    // (`rust/api.rs:1529-1536`). Budget is 3 so a missing honour shows as 4 captured
    // requests rather than as a coincidental stop.
    let (url, stop, rx, handle) = forever_mock(vec![
        Reply::error(429, "rate_limit_error", "lane3 429")
            .with_header("x-should-retry", "false")
            .with_header("retry-after", "0"),
    ]);
    let output = cli_with(
        work.path(),
        config.path(),
        &url,
        &[("CODENESS_MAX_RETRIES", "3")],
        &["-p", "ping"],
    );
    drop(stop);
    let requests = take(rx);
    handle.join().unwrap();
    assert_eq!(
        requests.len(),
        1,
        "`x-should-retry: false` was ignored and the 429 was retried {} times",
        requests.len() - 1
    );
    assert!(!output.status.success());
    assert!(stdout_json(&output)["is_error"].as_bool().unwrap_or(false));
}

#[test]
fn a_retryable_status_with_a_retry_after_directive_is_retried_once() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    // One 429 (retry-after: 0 so the test does not sleep), then success. `forever_mock`
    // repeats the LAST entry, so a client that wrongly kept retrying after a successful
    // turn shows up as 3+ captured requests instead of deadlocking on a spent mock.
    let (url, stop, rx, handle) = forever_mock(vec![
        Reply::error(429, "rate_limit_error", "lane3 transient").with_header("retry-after", "0"),
        Reply::json(ok_message("recovered").to_string()),
    ]);
    let output = cli_with(
        work.path(),
        config.path(),
        &url,
        &[("CODENESS_MAX_RETRIES", "2")],
        &["-p", "ping"],
    );
    drop(stop);
    let requests = take(rx);
    handle.join().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "the 429 should be retried once and then succeed"
    );
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    assert_eq!(stdout_json(&output)["result"], "recovered");
    // The retry is the SAME request, not a new shorter one: the transcript is unchanged.
    assert_eq!(requests[0].body["messages"], requests[1].body["messages"]);
}

// ---------------------------------------------------------------------------------------
// OpenAI-compatible transport
// ---------------------------------------------------------------------------------------

/// Runs the CLI against an OpenAI-format endpoint. Kept separate from `cli` because the
/// flag pair differs and the two paths must not be conflated.
fn cli_openai(
    work_dir: &std::path::Path,
    config_dir: &std::path::Path,
    base_url: &str,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(work_dir)
        .env("CODENESS_CONFIG_DIR", config_dir)
        .env("CODENESS_API_KEY", "lane3-fixture-key")
        .env_remove("NODE_ENV")
        // See the note at the `cli` helper.
        .env("CODENESS_BASE_URL", base_url)
        .env("ANTHROPIC_BASE_URL", base_url)
        .args([
            "--api-format",
            "openai",
            "--base-url",
            base_url,
            "--model",
            "lane3-gpt",
            "--output-format",
            "json",
            "--no-session-persistence",
        ])
        .args(args)
        .output()
        .expect("the codeness binary runs")
}

/// Chat Completions has no top-level `system` parameter and no `input_schema`, so the two
/// providers need genuinely different encodings. Measured on the wire:
/// `/v1/chat/completions`, body keys `[enable_thinking, max_tokens, messages, model, tools]`,
/// system as `messages[0].role == "system"`, tools as `{"type":"function","function":{…,"parameters":{…}}}`.
#[test]
fn the_openai_transport_encodes_the_same_request_in_chat_completions_form() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(
        json!({"id":"c1","object":"chat.completion","model":"lane3-gpt",
               "choices":[{"index":0,
                           "message":{"role":"assistant","content":"pong"},
                           "finish_reason":"stop"}],
               "usage":{"prompt_tokens":7,"completion_tokens":3}})
        .to_string(),
    )]);
    let output = cli_openai(
        work.path(),
        config.path(),
        &url,
        &["-p", "ping", "--tools", "Read"],
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    let request = &requests[0];
    assert!(
        request
            .request_line
            .starts_with("POST /v1/chat/completions"),
        "request line was {:?}",
        request.request_line
    );
    let body = &request.body;

    // The Messages-only fields must NOT appear here.
    for messages_only in ["system", "stop_sequences"] {
        assert!(
            body.get(messages_only).is_none(),
            "{messages_only} is a Messages field and leaked into a Chat Completions body"
        );
    }
    // …and the system prompt is instead a system ROLE message.
    let roles: Vec<&str> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles.first(),
        Some(&"system"),
        "Chat Completions carries the system prompt as messages[0], roles were {roles:?}"
    );
    assert!(
        roles.contains(&"user"),
        "the prompt must still be a user message, roles were {roles:?}"
    );

    // Tool schema key is `parameters` here and `input_schema` on Messages. Getting this
    // right for one provider and wrong for the other is the classic port bug.
    let tools = body["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools must be an array: {}", brief(body)));
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0]["type"], "function",
        "OpenAI tools are tagged 'function'"
    );
    assert!(
        tools[0]["function"]["parameters"].is_object(),
        "the OpenAI schema key is `parameters`: {}",
        tools[0]
    );
    assert!(
        tools[0]["function"].get("input_schema").is_none(),
        "an Anthropic `input_schema` leaked into a Chat Completions tool: {}",
        tools[0]
    );
}

/// `finish_reason` → `stop_reason`. The old `test_finish_reason_mapping` "verified" this by
/// asserting that two different string literals were different, which cannot fail. This one
/// drives the real mapping: the mock says `stop`, and the port must report `end_turn`.
#[test]
fn openai_finish_reason_stop_is_mapped_to_the_anthropic_stop_reason() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(
        json!({"id":"c2","object":"chat.completion","model":"lane3-gpt",
               "choices":[{"index":0,
                           "message":{"role":"assistant","content":"mapped"},
                           "finish_reason":"stop"}],
               "usage":{"prompt_tokens":7,"completion_tokens":3}})
        .to_string(),
    )]);
    let output = cli_openai(work.path(), config.path(), &url, &["-p", "ping"]);
    let _ = take(rx);
    handle.join().unwrap();
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    let result = stdout_json(&output);
    assert_eq!(
        result["stop_reason"], "end_turn",
        "`finish_reason: stop` must be normalised to Anthropic's `end_turn`, not echoed back"
    );
    assert_eq!(result["result"], "mapped");
    // Usage names differ per provider too: prompt/completion → input/output.
    assert_eq!(
        result["usage"]["input_tokens"], 7,
        "prompt_tokens must map to input_tokens"
    );
    assert_eq!(
        result["usage"]["output_tokens"], 3,
        "completion_tokens must map to output_tokens"
    );
}

// ---------------------------------------------------------------------------------------
// Modelled gaps — spec asserted, current behaviour known-wrong. Ignored so this file's
// red means "regression"; un-ignore each with the fix, or fold it into the gate once done.
// ---------------------------------------------------------------------------------------

/// Audit row #16 asked whether an empty tool list is omitted or sent as `[]`. Measured on
/// 2026-10-23 it was neither: the key was sent as JSON `null`, which the Messages API
/// rejects. Cause traced to `rust/providers.rs`, where the cache-breakpoint step read
/// `body["tools"].as_array_mut()` — a *mutable* index on a `serde_json::Value` object inserts
/// `Null` for a missing key, proven in isolation with a two-line `rustc` program
/// (`{}` -> `{"tools":null}`). That is why the key was present with caching on and absent
/// with caching off, while never holding an array.
///
/// Fixed since, by writing the array unconditionally. This test was `#[ignore]`d as a gap
/// record and is now a live regression guard: if the guard around the write ever comes back,
/// or the cache step goes back to indexing mutably, this fails.
#[test]
fn an_empty_tool_list_is_sent_as_an_empty_array() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &["-p", "ping", "--tools", ""],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;
    // Legacy keeps the key present with an empty array (`claude.ts:1717,3412,3471`), and
    // `null` is accepted by neither the API nor the type.
    assert_eq!(
        body.get("tools"),
        Some(&json!([])),
        "`tools` must be present and an empty array; measured {}",
        body_text(body)
    );
}

/// Audit row #22: legacy always sends `metadata.user_id` (`claude.ts:1720` -> `:509-534`,
/// a JSON string of device_id / account_uuid / session_id). Measured: no `metadata` key at
/// all on a real default request.
/// Audit row #22: legacy always sends `metadata.user_id` (`claude.ts:1720` -> `:509-534`,
/// a JSON string of device_id / account_uuid / session_id).
/// FIXED 2026-10-24: `api::api_metadata()` is spread into the shared anthropic body
/// builder (`rust/providers.rs`, which serves Anthropic+Bedrock+Vertex like legacy's
/// shared params). Recorded divergences in `api_metadata_value`: serde key ORDER is
/// alphabetical vs legacy insertion order (no `preserve_order` feature in this build),
/// and `account_uuid` is always `""` because the port has no account-info store —
/// byte-identical to legacy's own `?? ''` fallback, not parity with a logged-in run.
#[test]
fn gap_metadata_user_id_is_sent_on_every_request() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let body = &requests[0].body;
    let user_id = body["metadata"]["user_id"]
        .as_str()
        .unwrap_or_else(|| panic!("metadata.user_id missing entirely: {}", body_text(body)));
    let parsed: Value = serde_json::from_str(user_id).unwrap_or_else(|error| {
        panic!("metadata.user_id is not a JSON string ({error}): {user_id}")
    });
    for key in ["device_id", "account_uuid", "session_id"] {
        assert!(
            parsed.get(key).is_some(),
            "metadata.user_id should carry {key}, got {parsed}"
        );
    }
}

/// Audit row #19: legacy omits `is_error` on a successful tool result. The port used to write
/// `is_error:false` on every result; `ToolResult::error_flag` now carries the per-tool tri-state
/// (`src/tools/BashTool/BashTool.tsx:621` keeps `false` for a completed shell command, and every
/// non-shell mapper at `src/tools/MCPTool/MCPTool.ts:70-76` and friends omits the key). Lane 11
/// of round 51 made the wire match and un-ignored this.
#[test]
fn gap_a_successful_tool_result_omits_is_error() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("note.txt"), "hello from file\n").unwrap();
    let (url, rx, handle) = mock(vec![
        Reply::json(
            json!({"id":"m1","type":"message","role":"assistant","model":"lane3",
                   "content":[{"type":"tool_use","id":"tu_lane3","name":"Read",
                               "input":{"file_path":"note.txt"}}],
                   "stop_reason":"tool_use",
                   "usage":{"input_tokens":5,"output_tokens":2}})
            .to_string(),
        ),
        Reply::json(ok_message("done").to_string()),
    ]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &[
            "-p",
            "read note.txt",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
        ],
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    let tool_result = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap().to_vec())
        .find(|block| block["type"] == "tool_result")
        .expect("a tool_result block");
    assert!(
        tool_result.get("is_error").is_none(),
        "a successful tool result must not carry is_error: {tool_result}"
    );
}

/// Audit row #23. Legacy sends `temperature: 1` when and only when thinking is off
/// (`src/services/api/claude.ts:1697-1701`, applied at `:1723`) — with thinking enabled it
/// sends nothing, because the API requires 1 there anyway. Measured on the real binary, the
/// port omits `temperature` on BOTH branches, so the thinking-off request differs from
/// legacy's bytes. Functionally equal against the API default, which is why this records the
/// gap instead of failing the build.
/// Audit row #23. Legacy sends `temperature: 1` when and only when thinking is off
/// (`src/services/api/claude.ts:1697-1701`, applied at `:1723`) — with thinking enabled it
/// sends nothing, because the API requires 1 there anyway.
/// FIXED 2026-10-24: `anthropic_rich_body_with` now gates on the CONFIG-only
/// `hasThinking` (`:1601-1604`), not on whether a thinking block was emitted — see
/// the comment there for why the two differ. Un-ignored; the sibling
/// `temperature_is_omitted_while_thinking_is_enabled` guards the other branch.
#[test]
fn gap_temperature_is_sent_when_thinking_is_disabled() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &["--thinking", "disabled", "-p", "ping"],
    );
    let requests = take(rx);
    handle.join().unwrap();
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    let body = &requests[0].body;
    assert!(
        body.get("thinking").is_none(),
        "precondition: --thinking disabled should drop the thinking parameter, got {}",
        body["thinking"]
    );
    assert_eq!(
        body.get("temperature"),
        Some(&json!(1)),
        "with thinking off, legacy sends temperature: 1; measured {}",
        brief(body)
    );
}

/// The other half of audit #23, and it PASSES: with thinking on, legacy omits `temperature`
/// too. Recorded so a future "just always send temperature" change is caught, since that
/// would break the thinking-enabled branch specifically.
#[test]
fn temperature_is_omitted_while_thinking_is_enabled() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(work.path(), config.path(), &url, &["-p", "ping"]);
    let requests = take(rx);
    handle.join().unwrap();
    assert!(output.status.success(), "{}", stdout_or_empty(&output));
    let body = &requests[0].body;
    assert!(
        body["thinking"].is_object(),
        "precondition: the default request carries a thinking parameter"
    );
    assert!(
        body.get("temperature").is_none(),
        "temperature must be absent while thinking is enabled (`claude.ts:1699-1701`): {}",
        brief(body)
    );
}

/// Audit row #8, forward half: legacy sends `system` as a block array unconditionally
/// (`claude.ts:1382,3351-3375`), so the shape should not depend on a cache gate.
/// FIXED 2026-10-24: `anthropic_rich_body_with` no longer degrades to a bare string
/// when caching is off — see the comment on the `system` block in
/// `rust/providers.rs`, which also records the segmentation gap that remains open.
/// Un-ignored in the same commit that flipped the shape assertion in
/// `system_param_shape_follows_the_prompt_cache_gate`.
#[test]
fn gap_system_param_is_a_block_array_even_with_caching_disabled() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(work.path())
        .env("CODENESS_CONFIG_DIR", config.path())
        .env("CODENESS_API_KEY", "lane3-fixture-key")
        .env("DISABLE_PROMPT_CACHING", "1")
        .env_remove("NODE_ENV")
        // See the note at the `cli` helper.
        .env("CODENESS_BASE_URL", &url)
        .env("ANTHROPIC_BASE_URL", &url)
        .args([
            "--api-format",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--output-format",
            "json",
            "--no-session-persistence",
            "-p",
            "ping",
        ])
        .output()
        .expect("the codeness binary runs");
    let requests = take(rx);
    handle.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        requests[0].body["system"].is_array(),
        "`system` must not change type with the cache gate: {}",
        body_text(&requests[0].body)
    );
}

/// Audit row #15: legacy never puts a `cache_control` marker on a tool definition on the
/// main path (`claude.ts:1241-1251`); the port marks the last tool
/// (`rust/providers.rs:853-860`).
/// Audit row #15: legacy never puts a `cache_control` marker on a tool definition on the
/// main path (`claude.ts:1241-1251`); the port marked the last tool.
/// FIXED 2026-10-24 — un-ignored. The full trace of why the marker was an
/// invention despite `claude.ts:1394` saying otherwise is in
/// `anthropic_rich_body_with` (`rust/providers.rs`); the sibling unit test
/// `prompt_cache_markers_follow_legacy_breakpoints` flipped in the same commit
/// from asserting the last tool HAS the marker to asserting NO tool does.
#[test]
fn gap_no_tool_definition_carries_cache_control() {
    let work = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let (url, rx, handle) = mock(vec![Reply::json(ok_message("pong").to_string())]);
    let output = cli(
        work.path(),
        config.path(),
        &url,
        &["-p", "ping", "--tools", "Read"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = take(rx);
    handle.join().unwrap();
    let tools = requests[0].body["tools"].as_array().unwrap();
    assert!(
        !tools.is_empty(),
        "this test needs at least one tool definition"
    );
    for tool in tools {
        assert!(
            tool.get("cache_control").is_none(),
            "legacy sends no cache breakpoint on tool definitions: {tool}"
        );
    }
}
