//! r142 streamtool — the streaming tool executor over the real binary.
//!
//! Legacy's `StreamingToolExecutor` (`src/services/tools/StreamingToolExecutor.ts`)
//! starts a `tool_use` block as it streams, runs concurrency-safe calls beside
//! each other, keeps exclusive calls alone, yields progress immediately, and
//! emits completed results in arrival order (breaking only at an in-flight
//! exclusive call). This fixture drives the shipped `codeness` binary against a
//! loopback Messages endpoint and asserts the observable half of that contract:
//!
//! * both calls really execute (the Read sees the file, the Bash write lands on
//!   disk — nothing is mocked);
//! * the `tool_result` blocks in request 2 keep the model's call order;
//! * the SDK stream shows the read result, then the Bash `tool_progress`
//!   frame, then the Bash result — legacy's yield order for a safe call
//!   followed by an exclusive one;
//! * interrupting the run keeps the started call's real result, marks queued
//!   calls explicitly unexecuted, and sends no second provider request;
//! * interrupting a post-tool hook after a Write has completed preserves the
//!   original call and successful result in durable history;
//! * a concurrency-safe call really starts at `content_block_stop`: the mock
//!   Messages response stays open until the call's own WebFetch probe reaches
//!   a second loopback server, which is the ordered evidence that the safe
//!   group ran while the turn was still streaming (the exclusive Bash in the
//!   same batch still waits for the turn).
//!
//! The `discard()` half of the legacy executor has no binary-reachable producer
//! in this port: legacy calls it from `query.ts:723-736` when a streaming
//! attempt falls back, while the Rust transport resolves that fallback before a
//! turn (and therefore any tool call) exists. Its real-execution coverage lives
//! in `rust/streaming_tool_executor.rs`'s test module, which drives actual
//! `LocalTools` calls through a discard.
//!
//! Loopback only, fake credentials only: both `CODENESS_BASE_URL` and
//! `ANTHROPIC_BASE_URL` point at the mock, the same shape as
//! `tests/e2e_r123_tool_roundtrip.rs` (whose HTTP helpers this file copies —
//! `Cargo.toml` has no `[lib]`, so integration targets cannot share code).

use std::{
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Loopback Messages endpoint
// ---------------------------------------------------------------------------

struct Reply {
    content_type: &'static str,
    body: String,
}

impl Reply {
    fn sse(body: impl Into<String>) -> Self {
        Self {
            content_type: "text/event-stream",
            body: body.into(),
        }
    }

    /// A blocking Messages response, used by the non-streaming fallback.
    fn json(body: impl Into<String>) -> Self {
        Self {
            content_type: "application/json",
            body: body.into(),
        }
    }
}

/// One SSE frame. The stream-json output format asks the transport to stream,
/// so every reply here must be an event stream: a plain JSON body is treated as
/// a failed stream and re-issued non-streaming, which would make the tool batch
/// run twice and the frames disappear.
fn sse(event: &str, payload: &Value) -> String {
    format!(
        "event: {event}
data: {payload}

"
    )
}

fn streamed_message_start(id: &str) -> String {
    sse(
        "message_start",
        &json!({"type":"message_start","message":{
            "id": id, "type": "message", "role": "assistant", "model": "r142-model",
            "content": [], "stop_reason": null,
            "usage": {"input_tokens": 7, "output_tokens": 0}}}),
    )
}

fn streamed_tool_use(index: usize, id: &str, name: &str, input: &Value) -> String {
    let mut body = sse(
        "content_block_start",
        &json!({"type":"content_block_start","index": index,
            "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
    );
    body.push_str(&sse(
        "content_block_delta",
        &json!({"type":"content_block_delta","index": index,
            "delta":{"type":"input_json_delta","partial_json": input.to_string()}}),
    ));
    body.push_str(&sse(
        "content_block_stop",
        &json!({"type":"content_block_stop","index": index}),
    ));
    body
}

fn streamed_tool_turn(id: &str, calls: &[(&str, &str, Value)]) -> String {
    let mut body = streamed_message_start(id);
    for (index, (call_id, name, input)) in calls.iter().enumerate() {
        body.push_str(&streamed_tool_use(index, call_id, name, input));
    }
    body.push_str(&sse(
        "message_delta",
        &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"output_tokens":7}}),
    ));
    body.push_str(&sse("message_stop", &json!({"type":"message_stop"})));
    body
}

/// A tool turn whose connection closes before `message_stop`. The transport has
/// already yielded the `tool_use` block at `content_block_stop`, so this is
/// exactly legacy's fallback trigger: content was streamed, then the iteration
/// failed.
fn truncated_tool_turn(id: &str, calls: &[(&str, &str, Value)]) -> String {
    let mut body = streamed_message_start(id);
    for (index, (call_id, name, input)) in calls.iter().enumerate() {
        body.push_str(&streamed_tool_use(index, call_id, name, input));
    }
    body.push_str(&sse(
        "message_delta",
        &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
            "usage":{"output_tokens":7}}),
    ));
    body
}

/// The non-streaming answer the transport re-issues after the stream fails.
fn blocking_tool_turn(id: &str, call_id: &str, name: &str, input: &Value) -> Value {
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": "r143-model",
        "content": [{"type":"tool_use","id":call_id,"name":name,"input":input}],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 11, "output_tokens": 6}
    })
}

fn streamed_text_turn(id: &str, text: &str) -> String {
    let mut body = streamed_message_start(id);
    body.push_str(&sse(
        "content_block_start",
        &json!({"type":"content_block_start","index":0,
            "content_block":{"type":"text","text":""}}),
    ));
    body.push_str(&sse(
        "content_block_delta",
        &json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":text}}),
    ));
    body.push_str(&sse(
        "content_block_stop",
        &json!({"type":"content_block_stop","index":0}),
    ));
    body.push_str(&sse(
        "message_delta",
        &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
            "usage":{"output_tokens":4}}),
    ));
    body.push_str(&sse("message_stop", &json!({"type":"message_stop"})));
    body
}

#[derive(Debug, Clone)]
struct Captured {
    body: Value,
}

/// Serve `replies` in order, capturing every request. Ephemeral bind: a fixed
/// port would let one fixture read another's request.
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
            let mut socket = accept(&listener, Duration::from_secs(60))
                .expect("the CLI never reached the mock endpoint");
            let body_text = read_request(&mut socket);
            captured.push(Captured {
                body: serde_json::from_str(&body_text).unwrap_or_else(|error| {
                    panic!("the CLI sent a body that is not JSON ({error}): {body_text:.300}")
                }),
            });
            write_reply(&mut socket, &reply);
        }
        let _ = sender.send(captured);
    });
    (address, receiver, handle)
}

fn accept(listener: &TcpListener, timeout: Duration) -> Option<std::net::TcpStream> {
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((connection, _)) => return Some(connection),
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// Read one HTTP request body, honouring `Content-Length`.
///
/// The blocking flip belongs here: on Windows an accepted socket inherits the
/// listener's non-blocking mode, so a read straight after `accept` returns
/// os error 10035 instead of blocking.
fn read_request(socket: &mut std::net::TcpStream) -> String {
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(30)))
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
    String::from_utf8_lossy(&data[header_end..header_end + length]).to_string()
}

fn write_reply(socket: &mut std::net::TcpStream, reply: &Reply) {
    let payload = reply.body.as_bytes();
    write!(
        socket,
        "HTTP/1.1 200 Mocked
Content-Type: {}
Content-Length: {}
Connection: close

",
        reply.content_type,
        payload.len()
    )
    .unwrap();
    socket.write_all(payload).unwrap();
    socket.flush().unwrap();
    let _ = socket.shutdown(std::net::Shutdown::Both);
}

fn take(receiver: mpsc::Receiver<Vec<Captured>>) -> Vec<Captured> {
    receiver
        .recv_timeout(Duration::from_secs(120))
        .expect("the mock never received a request from the CLI")
}

fn scratch(tag: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("streamtool-r142")
        .join(tag);
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("scratch under target/");
    path
}

fn base_command(work: &Path, config: &Path, base_url: &str) -> Command {
    command_with_persistence(work, config, base_url, false)
}

fn command_with_persistence(work: &Path, config: &Path, base_url: &str, persist: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command
        .current_dir(work)
        .env("CODENESS_CONFIG_DIR", config)
        .env("CODENESS_API_KEY", "r142-streamtool-fixture-key")
        .env("DISABLE_PROMPT_CACHING", "0")
        .env_remove("NODE_ENV")
        .env_remove("CLAUDE_CODE_MAX_RETRIES")
        .env("CODENESS_MAX_RETRIES", "0")
        .env("CODENESS_BASE_URL", base_url)
        .env("ANTHROPIC_BASE_URL", base_url)
        .args([
            "--api-format",
            "anthropic",
            "--model",
            "claude-opus-5",
            "--output-format",
            "stream-json",
            "--verbose",
        ]);
    if !persist {
        command.arg("--no-session-persistence");
    }
    command
}

#[test]
fn malformed_tool_arguments_keep_early_results_durable_without_retry_or_queued_execution() {
    for (case, (raw, invalid_id, invalid_name)) in [
        ("{", "invalid-call", "Read"),
        ("{}{}", "invalid-call", "Read"),
        ("[]", "invalid-call", "Read"),
        ("null", "invalid-call", "Read"),
        ("{}", "valid-early", "Read"),
        ("{}", " ", "Read"),
        ("{}", "invalid-call", " "),
    ].into_iter().enumerate() {
        let work = scratch(&format!("malformed-{case}/work"));
        let config = scratch(&format!("malformed-{case}/config"));
        let marker = format!("actual read evidence {case}");
        std::fs::write(work.join("note.txt"), &marker).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let mut body = streamed_message_start("msg_malformed");
        body.push_str(&streamed_tool_use(0, "valid-early", "Read", &json!({"file_path":"note.txt"})));
        body.push_str(&streamed_tool_use(1, "valid-queued", "Write", &json!({"file_path":"must-not-exist.txt", "content":"unexecuted"})));
        body.push_str(&sse("content_block_start", &json!({
            "type":"content_block_start", "index":2,
            "content_block":{"type":"tool_use", "id":invalid_id, "name":invalid_name, "input":{}},
        })));
        body.push_str(&sse("content_block_delta", &json!({
            "type":"content_block_delta", "index":2,
            "delta":{"type":"input_json_delta", "partial_json":raw},
        })));
        body.push_str(&sse("content_block_stop", &json!({"type":"content_block_stop", "index":2})));
        body.push_str(&sse("message_delta", &json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}})));
        body.push_str(&sse("message_stop", &json!({"type":"message_stop"})));
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut socket = accept(&listener, Duration::from_secs(60)).expect("initial request");
            requests.push(read_request(&mut socket));
            write_reply(&mut socket, &Reply::sse(body));
            // Respond to any accidental retry so the child can finish and the
            // test reports the actual request count instead of a network timeout.
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        requests.push(read_request(&mut socket));
                        write_reply(&mut socket, &Reply::sse(streamed_text_turn("unexpected_retry", "unexpected retry")));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if done_rx.recv_timeout(Duration::from_millis(10)).is_ok() { break; }
                    }
                    Err(error) => panic!("mock accept failed: {error}"),
                }
            }
            requests.len()
        });
        let session_id = "c1a2b3c4-f9a0-4e75-8a91-a2b3c4d5e6f7";
        let output = command_with_persistence(&work, &config, &address, true)
            .args(["--session-id", session_id, "-p", "read then write", "--tools", "Read,Write", "--allowed-tools", "Read,Write"])
            .output().expect("the binary runs");
        done_tx.send(()).unwrap();
        assert_eq!(server.join().unwrap(), 1, "case {raw}: invalid arguments must never trigger a retry");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "case {raw}: stdout={stdout} stderr={stderr}");
        assert!(!work.join("must-not-exist.txt").exists(), "a queued call executed after protocol failure");
        let lines = ndjson(&stdout);
        let wire_calls: Vec<_> = lines.iter().flat_map(|line| {
            line["message"]["content"].as_array().into_iter().flatten()
        }).filter(|block| block["type"] == "tool_use").collect();
        assert_eq!(wire_calls.len(), 2, "only the two valid calls may be emitted: {stdout}");
        for id in ["valid-early", "valid-queued"] {
            assert_eq!(wire_calls.iter().filter(|call| call["id"] == id).count(), 1);
        }
        let result = |id: &str| lines.iter().find_map(|line| {
            line["message"]["content"].as_array()?.iter().find(|block| {
                block["type"] == "tool_result" && block["tool_use_id"] == id
            })
        });
        let early = result("valid-early").unwrap_or_else(|| panic!("real read result missing: {stdout} {stderr}"));
        assert!(early["content"].as_str().unwrap_or_default().contains(&marker));
        assert_ne!(early["is_error"], true);
        let queued = result("valid-queued").expect("queued call gets a non-execution result");
        assert_eq!(queued["is_error"], true);
        assert!(queued["content"].as_str().unwrap().contains("not executed"));
        assert!(result("invalid-call").is_none());
        assert!(!lines.iter().any(|line| line["message"]["content"].as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| block["type"] == "tool_use" && block["id"] == "invalid-call")
        })), "invalid arguments became an executable tool_use");
        let saved: Value = serde_json::from_slice(&std::fs::read(config.join(format!("data/sessions/{session_id}.json"))).expect("settled session exists")).unwrap();
        let blocks: Vec<_> = saved["rich_history"].as_array().unwrap().iter().flat_map(|message| message["content"].as_array().into_iter().flatten()).collect();
        // Persisted ContentBlock uses its serde representation, while the SDK
        // stream uses provider wire blocks. Check both paths independently.
        let serialized = serde_json::to_string(&blocks).unwrap();
        assert!(serialized.contains(&marker), "real result missing from durable history: {saved}");
        for id in ["valid-early", "valid-queued"] {
            assert_eq!(blocks.iter().filter(|block| block.get("ToolUse").is_some_and(|call| call["id"] == id)).count(), 1, "call pairing for {id}: {saved}");
            assert_eq!(blocks.iter().filter(|block| block.get("ToolResult").is_some_and(|result| result["id"] == id)).count(), 1, "result pairing for {id}: {saved}");
        }
        assert!(!serialized.contains("invalid-call"));
    }
}

#[test]
fn post_tool_hook_failure_persists_real_side_effect_result_before_returning() {
    let work = scratch("post-tool-hook-failure/work");
    let config = scratch("post-tool-hook-failure/config");
    let legacy_home = work.join("legacy-home");
    std::fs::create_dir_all(&legacy_home).unwrap();
    let written_path = work.join("written.txt");
    let queued_path = work.join("must-not-exist.txt");
    let hook_calls = work.join("post-write-hook-calls.jsonl");
    let hook_script = work.join("post-write-hook.cjs");
    let written_path_js = serde_json::to_string(&written_path.to_string_lossy()).unwrap();
    let hook_calls_js = serde_json::to_string(&hook_calls.to_string_lossy()).unwrap();
    let marker = "r146-write-completed-before-post-hook-failure";
    let hook_reason = "r146-post-write-hook-blocked";
    std::fs::write(
        &hook_script,
        format!(
            "const fs = require('fs');\n\
             const input = JSON.parse(fs.readFileSync(0, 'utf8'));\n\
             fs.appendFileSync({hook_calls_js}, JSON.stringify({{\n\
               event: input.event, call_id: input.call_id, result: input.tool_input,\n\
               written: fs.readFileSync({written_path_js}, 'utf8')\n\
             }}) + '\\n');\n\
             console.log(JSON.stringify({{ decision: 'block', reason: '{hook_reason}' }}));\n"
        ),
    )
    .unwrap();
    std::fs::write(
        config.join("settings.json"),
        json!({
            "hooks": {
                "PostToolUse": [{
                    "matcher": "Write",
                    "hooks": [{
                        "type": "command",
                        "command": format!("node \"{}\"", hook_script.display()),
                        "timeout": 20,
                    }],
                }],
            },
        })
        .to_string(),
    )
    .unwrap();

    let completed_id = "toolu_r146_written";
    let queued_id = "toolu_r146_queued";
    let completed_input = json!({"file_path":"written.txt", "content":marker});
    let queued_input = json!({"file_path":"must-not-exist.txt", "content":"unexecuted"});
    let first_reply = Reply::sse(streamed_tool_turn(
        "msg_r146_post_hook_failure",
        &[
            (completed_id, "Write", completed_input.clone()),
            (queued_id, "Write", queued_input.clone()),
        ],
    ));
    let listener = TcpListener::bind("127.0.0.1:0").expect("post-hook mock binds");
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        let mut socket = accept(&listener, Duration::from_secs(60)).expect("initial request");
        requests.push(read_request(&mut socket));
        write_reply(&mut socket, &first_reply);
        // Answer an accidental continuation so a broken CLI exits and reports
        // a concrete request count instead of waiting on a network timeout.
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    requests.push(read_request(&mut socket));
                    write_reply(
                        &mut socket,
                        &Reply::sse(streamed_text_turn(
                            "msg_r146_unexpected_continuation",
                            "unexpected continuation after a failed post-tool hook",
                        )),
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if done_rx.recv_timeout(Duration::from_millis(10)).is_ok() {
                        break;
                    }
                }
                Err(error) => panic!("post-hook mock accept failed: {error}"),
            }
        }
        requests.len()
    });

    let session_id = "d146f5b0-8d6e-4c95-a146-74ef14600001";
    let output = command_with_persistence(&work, &config, &address, true)
        .env("CLAUDE_CONFIG_DIR", &legacy_home)
        .args([
            "--session-id",
            session_id,
            "-p",
            "write both files",
            "--tools",
            "Write",
            "--allowed-tools",
            "Write",
        ])
        .output()
        .expect("the codeness binary runs");
    let _ = done_tx.send(());
    let request_count = server.join().expect("post-hook mock exits");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        request_count, 1,
        "a failed post-tool hook must stop before another provider request: stdout={stdout:.2000} stderr={stderr:.1000}"
    );
    assert!(
        !output.status.success(),
        "the post-tool hook failure must be returned: stdout={stdout:.2000} stderr={stderr:.1000}"
    );
    assert!(
        stdout.contains(hook_reason) || stderr.contains(hook_reason),
        "the configured hook must cause the failure: stdout={stdout:.2000} stderr={stderr:.1000}"
    );
    assert_eq!(
        std::fs::read_to_string(&written_path).expect("the first Write completed"),
        marker
    );
    assert!(
        !queued_path.exists(),
        "the second exclusive Write must not start after the first post-hook fails"
    );
    let hook_log = std::fs::read_to_string(&hook_calls).expect("the post-write hook ran");
    let observations = ndjson(&hook_log);
    assert_eq!(observations.len(), 1, "only the completed Write runs its hook");
    assert_eq!(observations[0]["event"], "PostToolUse");
    assert_eq!(observations[0]["call_id"], completed_id);
    assert_eq!(observations[0]["written"], marker);
    assert_eq!(observations[0]["result"]["is_error"], false);

    let saved: Value = serde_json::from_slice(
        &std::fs::read(config.join(format!("data/sessions/{session_id}.json")))
            .expect("completed side effect must be persisted before the error is returned"),
    )
    .expect("the settled session is JSON");
    let blocks: Vec<_> = saved["rich_history"]
        .as_array()
        .expect("rich history is persisted")
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .collect();
    for (id, input) in [(completed_id, &completed_input), (queued_id, &queued_input)] {
        let calls: Vec<_> = blocks
            .iter()
            .filter_map(|block| block.get("ToolUse"))
            .filter(|call| call["id"] == id)
            .collect();
        assert_eq!(calls.len(), 1, "original call pairing for {id}: {saved}");
        assert_eq!(calls[0]["name"], "Write");
        assert_eq!(&calls[0]["input"], input, "the original input survives: {saved}");
        let results: Vec<_> = blocks
            .iter()
            .filter_map(|block| block.get("ToolResult"))
            .filter(|result| result["id"] == id)
            .collect();
        assert_eq!(results.len(), 1, "durable result pairing for {id}: {saved}");
        if id == completed_id {
            assert_eq!(results[0]["is_error"], false, "the successful Write stays successful: {saved}");
            assert_eq!(
                results[0]["content"],
                "File created successfully at: written.txt",
                "the persisted result is the actual tool output: {saved}"
            );
        } else {
            assert_eq!(results[0]["is_error"], true);
            assert!(
                results[0]["content"].as_str().unwrap_or_default().contains("not executed"),
                "the queued call must be recorded as unexecuted: {saved}"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum EarlyReadBatchFailure {
    MixedStructuredOutput,
    Budget,
    RequestedForbiddenTool,
}

fn assert_early_read_result_survives_batch_failure(case: EarlyReadBatchFailure) {
    let (tag, expected_error) = match case {
        EarlyReadBatchFailure::MixedStructuredOutput => (
            "early-read-mixed-structured-output",
            "StructuredOutput must be the sole call under --json-schema",
        ),
        EarlyReadBatchFailure::Budget => ("early-read-budget", "Exceeded USD budget"),
        EarlyReadBatchFailure::RequestedForbiddenTool => (
            "early-read-requested-forbidden-tool",
            "The provider requested another tool while preparing the final answer.",
        ),
    };
    let requested_forbidden = matches!(case, EarlyReadBatchFailure::RequestedForbiddenTool);
    let work = scratch(&format!("{tag}/work"));
    let config = scratch(&format!("{tag}/config"));
    let legacy_home = work.join("legacy-home");
    std::fs::create_dir_all(&legacy_home).unwrap();
    let marker = format!("r146-real-read-result-{tag}");
    std::fs::write(work.join("note.txt"), &marker).unwrap();
    let hook_entered = work.join("read-hook-entered");
    let release_hook = work.join("release-read-hook");
    let hook_log = work.join("read-hook.jsonl");
    let hook_script = work.join("read-hook.cjs");
    let hook_entered_js = serde_json::to_string(&hook_entered.to_string_lossy()).unwrap();
    let release_hook_js = serde_json::to_string(&release_hook.to_string_lossy()).unwrap();
    let hook_log_js = serde_json::to_string(&hook_log.to_string_lossy()).unwrap();
    std::fs::write(
        &hook_script,
        format!(
            "const fs = require('fs');\n\
             const input = JSON.parse(fs.readFileSync(0, 'utf8'));\n\
             fs.appendFileSync({hook_log_js}, JSON.stringify(input) + '\\n');\n\
             fs.writeFileSync({hook_entered_js}, 'Read admitted before the provider tail');\n\
             const deadline = Date.now() + 15000;\n\
             while (!fs.existsSync({release_hook_js})) {{\n\
               if (Date.now() >= deadline) throw new Error('provider never released the Read hook');\n\
               Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);\n\
             }}\n\
             console.log(JSON.stringify({{ decision: 'allow' }}));\n"
        ),
    )
    .unwrap();
    std::fs::write(
        config.join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": if requested_forbidden { "*" } else { "Read" },
                    "hooks": [{
                        "type": "command",
                        "command": format!("node \"{}\"", hook_script.display()),
                        "timeout": 20,
                    }],
                }],
            },
        })
        .to_string(),
    )
    .unwrap();

    let read_id = "toolu_r146_before_batch_failure";
    let queued_id = "toolu_r146_after_batch_failure";
    let read_input = json!({"file_path":"note.txt"});
    let queued_input = json!({"file_path":"must-not-exist.txt", "content":"unexecuted"});
    let mut head = streamed_message_start("msg_r146_early_read_batch_failure");
    head.push_str(&streamed_tool_use(0, read_id, "Read", &read_input));
    let mut tail = streamed_tool_use(
        1, queued_id, if requested_forbidden { "NotAdvertised" } else { "Write" }, &queued_input,
    );
    if matches!(case, EarlyReadBatchFailure::MixedStructuredOutput) {
        tail.push_str(&streamed_tool_use(
            2,
            "toolu_r146_mixed_structured_output",
            "StructuredOutput",
            &json!({"answer":"the batch is invalid despite this schema-valid payload"}),
        ));
    }
    // message_start reported only seven input tokens. In the budget case the
    // expensive output usage arrives after the Read's admission barrier, so
    // crossing the $0.01 ceiling cannot prevent that earlier admission.
    let output_tokens = if matches!(case, EarlyReadBatchFailure::Budget) { 1_000_000 } else { 7 };
    tail.push_str(&sse(
        "message_delta",
        &json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"},
            "usage":{"output_tokens":output_tokens}}),
    ));
    tail.push_str(&sse("message_stop", &json!({"type":"message_stop"})));
    let listener = TcpListener::bind("127.0.0.1:0").expect("early Read mock binds");
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (done_tx, done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        if requested_forbidden {
            let Some(mut socket) = accept(&listener, Duration::from_secs(30)) else {
                return (requests, false);
            };
            requests.push(read_request(&mut socket));
            // A complete, signed thinking-only end_turn requests one recovery
            // round without spending a tool result or a visible-answer turn.
            let mut thinking = streamed_message_start("msg_r146_requested_thinking_only");
            for (event, payload) in [
                ("content_block_start", json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"thinking","thinking":"","signature":""}})),
                ("content_block_delta", json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"thinking_delta","thinking":"plan the requested Read"}})),
                ("content_block_delta", json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"signature_delta","signature":"sig-r146-requested-read"}})),
                ("content_block_stop", json!({"type":"content_block_stop","index":0})),
                ("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                    "usage":{"output_tokens":4}})),
                ("message_stop", json!({"type":"message_stop"})),
            ] {
                thinking.push_str(&sse(event, &payload));
            }
            write_reply(&mut socket, &Reply::sse(thinking));
        }
        let Some(mut socket) = accept(&listener, Duration::from_secs(30)) else {
            return (requests, false);
        };
        requests.push(read_request(&mut socket));
        begin_sse(&mut socket);
        write_chunk(&mut socket, &head);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_entered.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let admitted_before_tail = hook_entered.exists();
        write_chunk(&mut socket, &tail);
        finish_sse(&mut socket);
        drop(socket);
        // The callback is still inside PreToolUse. Releasing it after writing
        // the tail guarantees a real admitted Read and a later batch failure
        // without relying on a fixed delay for the worker to finish.
        std::fs::write(&release_hook, "continue").unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    requests.push(read_request(&mut socket));
                    write_reply(
                        &mut socket,
                        &Reply::sse(streamed_text_turn(
                            "msg_r146_unexpected_batch_retry",
                            "unexpected request after failed batch validation",
                        )),
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if done_rx.recv_timeout(Duration::from_millis(10)).is_ok() {
                        break;
                    }
                }
                Err(error) => panic!("early Read mock accept failed: {error}"),
            }
        }
        (requests, admitted_before_tail)
    });
    let session_id = match case {
        EarlyReadBatchFailure::MixedStructuredOutput => "d146f5b0-8d6e-4c95-a146-74ef14600003",
        EarlyReadBatchFailure::Budget => "d146f5b0-8d6e-4c95-a146-74ef14600004",
        EarlyReadBatchFailure::RequestedForbiddenTool => "d146f5b0-8d6e-4c95-a146-74ef14600005",
    };
    let schema = json!({
        "type":"object", "properties":{"answer":{"type":"string"}},
        "required":["answer"], "additionalProperties":false,
    }).to_string();
    let mut command = command_with_persistence(&work, &config, &address, true);
    command.env("CLAUDE_CONFIG_DIR", &legacy_home).args([
        "--session-id", session_id, "-p", "read the note then write", "--tools", "Read,Write",
        "--allowed-tools", "Read,Write",
    ]);
    match case {
        EarlyReadBatchFailure::MixedStructuredOutput => { command.args(["--json-schema", &schema]); }
        EarlyReadBatchFailure::Budget => { command.args(["--max-budget-usd", "0.01"]); }
        EarlyReadBatchFailure::RequestedForbiddenTool => {}
    }
    let output = command.output().expect("the codeness binary runs");
    let _ = done_tx.send(());
    let (requests, admitted_before_tail) = server.join().expect("early Read mock exits");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        admitted_before_tail,
        "the Read must be admitted before the later batch failure: stdout={stdout:.2400} stderr={stderr:.1000}"
    );
    assert_eq!(
        requests.len(), if requested_forbidden { 2 } else { 1 },
        "a failed batch must settle the early Read without retrying: stdout={stdout:.2400} stderr={stderr:.1000}"
    );
    if requested_forbidden {
        let follow_up: Value = serde_json::from_str(&requests[1]).expect("Requested request is JSON");
        let advertised: Vec<_> = follow_up["tools"].as_array().expect("Requested tools remain advertised")
            .iter().filter_map(|tool| tool["name"].as_str()).collect();
        assert!(advertised.contains(&"Read"), "Read must remain allowed: {follow_up}");
        assert!(!advertised.contains(&"NotAdvertised"), "the rejected tool must be disabled: {follow_up}");
        let replay: Vec<_> = follow_up["messages"].as_array().expect("Requested history")
            .iter().flat_map(|message| message["content"].as_array().into_iter().flatten()).collect();
        assert!(replay.iter().any(|block| block["type"] == "thinking"
            && block["thinking"] == "plan the requested Read"
            && block["signature"] == "sig-r146-requested-read"), "signed thinking must replay: {follow_up}");
        assert!(follow_up["messages"].to_string().contains("Continue the user's task."),
            "the second request must enter Requested recovery: {follow_up}");
    }
    assert!(!output.status.success(), "the invalid batch must fail: stdout={stdout:.2400} stderr={stderr:.1000}");
    assert!(
        stdout.contains(expected_error) || stderr.contains(expected_error),
        "the expected batch validation must cause the failure: stdout={stdout:.2400} stderr={stderr:.1000}"
    );
    assert!(!work.join("must-not-exist.txt").exists(), "queued Write ran after batch failure");
    let hooks = ndjson(&std::fs::read_to_string(&hook_log).expect("the early Read hook ran"));
    assert_eq!(hooks.len(), 1, "the admitted Read's hook runs once");
    assert_eq!(hooks[0]["event"], "PreToolUse");
    assert_eq!(hooks[0]["call_id"], read_id);
    assert_eq!(hooks[0]["tool_input"], read_input);
    let lines = ndjson(&stdout);
    if matches!(case, EarlyReadBatchFailure::Budget) {
        let envelope = lines.iter().find(|line| line["type"] == "result").expect("terminal result");
        assert_eq!(envelope["subtype"], "error_max_budget_usd", "{stdout}");
        assert!(
            envelope["total_cost_usd"].as_f64().expect("priced provider usage") > 0.01,
            "the final usage must actually cross the spending ceiling: {stdout}"
        );
    }
    let saved: Value = serde_json::from_slice(
        &std::fs::read(config.join(format!("data/sessions/{session_id}.json")))
            .expect("the early Read result must remain durable after batch failure"),
    ).expect("the settled session is JSON");
    let blocks: Vec<_> = saved["rich_history"].as_array().expect("rich history")
        .iter().flat_map(|message| message["content"].as_array().into_iter().flatten()).collect();
    for (id, input) in [(read_id, &read_input), (queued_id, &queued_input)] {
        let calls: Vec<_> = blocks.iter().filter_map(|block| block.get("ToolUse"))
            .filter(|call| call["id"] == id).collect();
        let results: Vec<_> = blocks.iter().filter_map(|block| block.get("ToolResult"))
            .filter(|result| result["id"] == id).collect();
        let wire_results: Vec<_> = lines.iter()
            .flat_map(|line| line["message"]["content"].as_array().into_iter().flatten())
            .filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == id).collect();
        if requested_forbidden && id == queued_id {
            assert!(calls.is_empty(), "the disabled tool must never be admitted: {saved}");
            assert!(results.is_empty(), "the disabled tool must never produce a durable receipt: {saved}");
            assert!(wire_results.is_empty(), "the disabled tool must never produce an SDK receipt: {stdout}");
            continue;
        }
        assert_eq!(calls.len(), 1, "the original call is saved once: {saved}");
        assert_eq!(&calls[0]["input"], input, "the original call input survives: {saved}");
        assert_eq!(results.len(), 1, "the result is saved once: {saved}");
        assert_eq!(wire_results.len(), 1, "the SDK result is emitted once: {stdout}");
        assert_eq!(wire_results[0]["content"], results[0]["content"]);
        if id == read_id {
            assert_eq!(results[0]["is_error"], false, "the admitted Read must finish: {saved}");
            assert_ne!(wire_results[0]["is_error"], true);
            assert!(results[0]["content"].as_str().unwrap_or_default().contains(&marker), "real Read bytes missing: {saved}");
        } else {
            assert_eq!(results[0]["is_error"], true);
            assert_eq!(wire_results[0]["is_error"], true);
            assert!(results[0]["content"].as_str().unwrap_or_default().contains("not executed"), "queued call missing non-execution result: {saved}");
        }
    }
}

#[test]
fn mixed_structured_output_batch_preserves_the_early_read_and_stops_queued_write() {
    assert_early_read_result_survives_batch_failure(EarlyReadBatchFailure::MixedStructuredOutput);
}

#[test]
fn budget_crossing_preserves_the_early_read_and_stops_queued_write() {
    assert_early_read_result_survives_batch_failure(EarlyReadBatchFailure::Budget);
}

#[test]
fn requested_recovery_preserves_the_early_read_when_a_later_tool_is_not_advertised() {
    assert_early_read_result_survives_batch_failure(EarlyReadBatchFailure::RequestedForbiddenTool);
}

#[test]
fn signed_recovery_keeps_distinct_response_boundaries_through_tools_and_cli_resume() {
    const FIRST_THINKING: &str = "r147 recovery before the Read";
    const FIRST_SIGNATURE: &str = "sig-r147-recovery-response-a";
    const FIRST_REDACTED: &str = "opaque-r147-recovery-response-a";
    const TOOL_THINKING: &str = "r147 use the advertised Read";
    const TOOL_SIGNATURE: &str = "sig-r147-tool-response-b";
    const READ_ID: &str = "toolu_r147_recovery_read";
    const RECOVERY: &str = "Continue the user's task. If you need an available tool to do the work, call it now. Otherwise, give the user your final answer.";

    fn append_thinking(body: &mut String, index: usize, text: &str, signature: &str) {
        for (event, payload) in [
            ("content_block_start", json!({"type":"content_block_start","index":index,
                "content_block":{"type":"thinking","thinking":"","signature":""}})),
            ("content_block_delta", json!({"type":"content_block_delta","index":index,
                "delta":{"type":"thinking_delta","thinking":text}})),
            ("content_block_delta", json!({"type":"content_block_delta","index":index,
                "delta":{"type":"signature_delta","signature":signature}})),
            ("content_block_stop", json!({"type":"content_block_stop","index":index})),
        ] {
            body.push_str(&sse(event, &payload));
        }
    }

    fn finish_turn(body: &mut String, stop: &str) {
        body.push_str(&sse("message_delta", &json!({"type":"message_delta",
            "delta":{"stop_reason":stop},"usage":{"output_tokens":7}})));
        body.push_str(&sse("message_stop", &json!({"type":"message_stop"})));
    }

    fn assert_wire_boundaries(body: &Value, includes_tool_response: bool) {
        let messages = body["messages"].as_array().expect("provider message history");
        let first = messages.iter().position(|message| {
            message["role"] == "assistant" && message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| block["signature"] == FIRST_SIGNATURE)
            })
        }).expect("response A must remain on the actual provider wire");
        let blocks = messages[first]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "response A cannot absorb another response: {body}");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], FIRST_THINKING);
        assert_eq!(blocks[0]["signature"], FIRST_SIGNATURE);
        assert_eq!(blocks[1]["type"], "redacted_thinking");
        assert_eq!(blocks[1]["data"], FIRST_REDACTED);
        let recovery = &messages[first + 1];
        assert_eq!(recovery["role"], "user", "the recovery keeps its user boundary: {body}");
        let recovery_blocks = recovery["content"].as_array().unwrap();
        assert_eq!(recovery_blocks.len(), 1, "the recovery is not duplicated: {body}");
        assert_eq!(recovery_blocks[0]["type"], "text");
        assert_eq!(recovery_blocks[0]["text"], RECOVERY);
        let all_blocks: Vec<_> = messages.iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten()).collect();
        assert_eq!(all_blocks.iter().filter(|block| block["signature"] == FIRST_SIGNATURE).count(), 1);
        assert_eq!(all_blocks.iter().filter(|block| block["data"] == FIRST_REDACTED).count(), 1);
        assert_eq!(all_blocks.iter().filter(|block| block["text"] == RECOVERY).count(), 1);
        if includes_tool_response {
            let tool = messages.iter().position(|message| {
                message["role"] == "assistant" && message["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| block["id"] == READ_ID && block["type"] == "tool_use")
                })
            }).expect("response B must retain its tool call");
            assert_eq!(tool, first + 2, "responses A and B stay separate: {body}");
            let tool_blocks = messages[tool]["content"].as_array().unwrap();
            assert_eq!(tool_blocks[0]["type"], "thinking");
            assert_eq!(tool_blocks[0]["thinking"], TOOL_THINKING);
            assert_eq!(tool_blocks[0]["signature"], TOOL_SIGNATURE);
            assert_eq!(tool_blocks[1]["type"], "tool_use");
            assert_eq!(tool_blocks[1]["id"], READ_ID);
            assert_eq!(tool_blocks[1]["input"], json!({"file_path":"note.txt"}));
            assert_eq!(all_blocks.iter().filter(|block| block["signature"] == TOOL_SIGNATURE).count(), 1);
            assert_eq!(all_blocks.iter().filter(|block| block["type"] == "tool_use" && block["id"] == READ_ID).count(), 1);
            assert_eq!(all_blocks.iter().filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == READ_ID).count(), 1);
            assert_eq!(messages[tool + 1]["role"], "user");
        } else {
            assert_eq!(all_blocks.iter().filter(|block| block["signature"] == TOOL_SIGNATURE).count(), 0);
            assert_eq!(all_blocks.iter().filter(|block| block["type"] == "tool_result").count(), 0);
        }
    }

    fn assert_private_boundaries(saved: &Value, marker: &str) {
        let history = saved["rich_history"].as_array().expect("private rich history");
        let first = history.iter().position(|message| message["role"] == "assistant"
            && message["content"].as_array().is_some_and(|blocks| blocks.iter().any(|block| {
                block["Thinking"]["signature"] == FIRST_SIGNATURE
            }))).expect("response A must survive private persistence");
        let blocks = history[first]["content"].as_array().unwrap();
        assert_eq!(blocks, &vec![
            json!({"Thinking":{"thinking":FIRST_THINKING,"signature":FIRST_SIGNATURE}}),
            json!({"RedactedThinking":{"data":FIRST_REDACTED}}),
        ], "response A keeps exact native blocks in order: {saved}");
        assert_eq!(history[first + 1]["role"], "user");
        assert_eq!(history[first + 1]["isMeta"], true, "recovery remains private meta history");
        assert_eq!(history[first + 1]["content"], json!([{"Text":RECOVERY}]));
        let tool = history.iter().position(|message| message["role"] == "assistant"
            && message["content"].as_array().is_some_and(|blocks| blocks.iter().any(|block| {
                block["ToolUse"]["id"] == READ_ID
            }))).expect("response B is durable");
        assert_eq!(tool, first + 2, "response A must not merge into response B: {saved}");
        assert_eq!(history[tool]["content"][0], json!({"Thinking":{
            "thinking":TOOL_THINKING,"signature":TOOL_SIGNATURE}}));
        let all_blocks: Vec<_> = history.iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten()).collect();
        for signature in [FIRST_SIGNATURE, TOOL_SIGNATURE] {
            assert_eq!(all_blocks.iter().filter(|block| block["Thinking"]["signature"] == signature).count(), 1);
        }
        assert_eq!(all_blocks.iter().filter(|block| block["RedactedThinking"]["data"] == FIRST_REDACTED).count(), 1);
        assert_eq!(all_blocks.iter().filter(|block| block["Text"] == RECOVERY).count(), 1);
        assert_eq!(all_blocks.iter().filter(|block| block["ToolUse"]["id"] == READ_ID).count(), 1);
        let results: Vec<_> = all_blocks.iter().filter_map(|block| block.get("ToolResult"))
            .filter(|result| result["id"] == READ_ID).collect();
        assert_eq!(results.len(), 1, "the Read receipt persists exactly once");
        assert_eq!(results[0]["is_error"], false);
        assert!(results[0]["content"].as_str().unwrap_or_default().contains(marker));
        assert!(!saved["messages"].to_string().contains(RECOVERY),
            "the synthetic recovery must not become a visible user turn");
    }

    let work = scratch("signed-recovery-success/work");
    let config = scratch("signed-recovery-success/config");
    let legacy_home = work.join("legacy-home");
    std::fs::create_dir_all(&legacy_home).unwrap();
    let marker = "r147-real-file-read-after-native-only-recovery";
    std::fs::write(work.join("note.txt"), marker).unwrap();
    let mut first = streamed_message_start("msg_r147_completed_native_only_a");
    append_thinking(&mut first, 0, FIRST_THINKING, FIRST_SIGNATURE);
    first.push_str(&sse("content_block_start", &json!({"type":"content_block_start","index":1,
        "content_block":{"type":"redacted_thinking","data":FIRST_REDACTED}})));
    first.push_str(&sse("content_block_stop", &json!({"type":"content_block_stop","index":1})));
    finish_turn(&mut first, "end_turn");
    let mut tools = streamed_message_start("msg_r147_signed_tool_response_b");
    append_thinking(&mut tools, 0, TOOL_THINKING, TOOL_SIGNATURE);
    tools.push_str(&streamed_tool_use(1, READ_ID, "Read", &json!({"file_path":"note.txt"})));
    finish_turn(&mut tools, "tool_use");
    let (address, receiver, server) = mock(vec![
        Reply::sse(first),
        Reply::sse(tools),
        Reply::sse(streamed_text_turn("msg_r147_final", "r147 first task complete")),
    ]);
    let session_id = "d147f5b0-8d6e-4c95-a147-74ef14700001";
    let output = command_with_persistence(&work, &config, &address, true)
        .env("CLAUDE_CONFIG_DIR", &legacy_home)
        .args(["--session-id", session_id, "-p", "read note.txt and report",
            "--tools", "Read", "--allowed-tools", "Read"])
        .output().expect("the initial CLI runs");
    let requests = take(receiver);
    server.join().expect("initial recovery provider exits");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "initial recovery failed: stdout={stdout:.2400} stderr={stderr:.1200}");
    assert_eq!(requests.len(), 3, "one recovery, one tool batch and one final response");
    assert_wire_boundaries(&requests[1].body, false);
    assert_wire_boundaries(&requests[2].body, true);
    let (_, receipt) = tool_result(&requests[2].body, READ_ID).expect("actual Read in final request");
    assert_ne!(receipt["is_error"], true);
    assert!(receipt["content"].to_string().contains(marker));
    let lines = ndjson(&stdout);
    assert_eq!(lines.iter().filter(|line| stream_has_tool_result(line, READ_ID)).count(), 1);
    assert_eq!(lines.iter().filter(|line| line["type"] == "result" && line["subtype"] == "success").count(), 1);
    let session_path = config.join(format!("data/sessions/{session_id}.json"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&session_path)
        .expect("successful recovery session exists")).unwrap();
    assert_private_boundaries(&saved, marker);

    let (resume_address, resume_receiver, resume_server) = mock(vec![
        Reply::sse(streamed_text_turn("msg_r147_resumed_final", "r147 resumed task complete")),
    ]);
    let resumed = command_with_persistence(&work, &config, &resume_address, true)
        .env("CLAUDE_CONFIG_DIR", &legacy_home)
        .args(["--resume", session_id, "-p", "confirm the previous note was read",
            "--tools", "Read", "--allowed-tools", "Read"])
        .output().expect("the resumed CLI runs");
    let resume_requests = take(resume_receiver);
    resume_server.join().expect("resume provider exits");
    let resumed_stdout = String::from_utf8_lossy(&resumed.stdout);
    let resumed_stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(resumed.status.success(), "resume failed: stdout={resumed_stdout:.2400} stderr={resumed_stderr:.1200}");
    assert_eq!(resume_requests.len(), 1, "resume must replay, without repeating the Read");
    assert_wire_boundaries(&resume_requests[0].body, true);
    let resumed_wire = resume_requests[0].body["messages"].to_string();
    assert!(resumed_wire.contains("r147 first task complete"), "the first answer survives resume");
    assert!(resumed_wire.contains("confirm the previous note was read"));
    let resumed_lines = ndjson(&resumed_stdout);
    assert!(!resumed_lines.iter().any(|line| stream_has_tool_result(line, READ_ID)),
        "resume must not reexecute an old tool call");
    let resaved: Value = serde_json::from_slice(&std::fs::read(&session_path)
        .expect("resumed session remains durable")).unwrap();
    assert_private_boundaries(&resaved, marker);
}

fn cli(work: &Path, config: &Path, base_url: &str, args: &[&str]) -> std::process::Output {
    base_command(work, config, base_url)
        .args(args)
        .output()
        .expect("the codeness binary runs")
}

/// Every JSON line the stream-json writer emitted, parsed.
fn ndjson(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line.trim())
                .unwrap_or_else(|error| panic!("stdout line was not JSON ({error}): {line:.400}"))
        })
        .collect()
}

/// The `tool_result` block for `id` in a request body, with its role.
fn tool_result<'a>(body: &'a Value, id: &str) -> Option<(&'a str, &'a Value)> {
    body["messages"]
        .as_array()?
        .iter()
        .flat_map(|message| {
            let role = message["role"].as_str().unwrap_or_default();
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |block| (role, block))
        })
        .find(|(_, block)| block["type"] == "tool_result" && block["tool_use_id"] == id)
}

/// Does one stream-json line carry the `tool_result` for `id`?
///
/// Stream frames and request bodies put the blocks in different places
/// (`message.content` vs `messages[].content`), and the line-level assertion
/// must not confuse the two.
fn stream_has_tool_result(line: &Value, id: &str) -> bool {
    line["type"] == "user"
        && line["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
}

/// The position in `messages[].content[]` of the `tool_result` for `id`, in
/// wire order.
fn result_position(body: &Value, id: &str) -> Option<usize> {
    let mut position = 0;
    for message in body["messages"].as_array()? {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" {
                if block["tool_use_id"] == id {
                    return Some(position);
                }
                position += 1;
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// The ordering fixture
// ---------------------------------------------------------------------------

#[test]
fn a_safe_read_and_an_exclusive_write_run_in_call_order_with_progress_between() {
    let work = scratch("order/work");
    let config = scratch("order/config");
    // Read-only arm: the tool the executor may start beside later calls.
    let read_marker = "r142-read-marker-7f3";
    std::fs::write(work.join("note.txt"), format!("{read_marker}\n")).unwrap();
    // Exclusive arm: a Bash write, which also owns the `tool_progress` frame
    // (the SDK gate is Bash/PowerShell — legacy's Read emits no progress).
    let write_marker = "r142-write-marker-b21";
    let (url, rx, handle) = mock(vec![
        Reply::sse(streamed_tool_turn(
            "msg_r142_order",
            &[
                ("toolu_r142_read", "Read", json!({"file_path": "note.txt"})),
                (
                    "toolu_r142_write",
                    "Bash",
                    json!({
                        "command": format!("printf '%s' '{write_marker}' > written.txt"),
                        "description": "r142 streamtool write"
                    }),
                ),
            ],
        )),
        Reply::sse(streamed_text_turn("msg_r142_order_done", "batch finished")),
    ]);

    let output = cli(
        &work,
        &config,
        &url,
        &[
            "-p",
            "read then write",
            "--tools",
            "Read,Bash",
            "--allowed-tools",
            "Read,Bash",
        ],
    );
    let requests = take(rx);
    handle.join().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "the streaming tool batch failed: stdout={stdout:.1200} stderr={stderr:.800}"
    );
    assert_eq!(requests.len(), 2, "one tool round trip is two requests");

    // --- both calls really ran -------------------------------------------
    let (write_role, write_result) = tool_result(&requests[1].body, "toolu_r142_write")
        .unwrap_or_else(|| {
            panic!(
                "the Bash call produced no tool_result: {}",
                requests[1].body
            )
        });
    assert_eq!(write_role, "user");
    let written = std::fs::read_to_string(work.join("written.txt")).unwrap_or_else(|error| {
        panic!("the Bash write did not land ({error}); result={write_result}")
    });
    assert_eq!(
        written, write_marker,
        "the exclusive call must have executed for real; result={write_result}"
    );
    let (read_role, read_result) = tool_result(&requests[1].body, "toolu_r142_read")
        .unwrap_or_else(|| panic!("the Read produced no tool_result: {}", requests[1].body));
    assert_eq!(read_role, "user", "a tool_result travels in a user message");
    assert!(
        read_result["content"]
            .as_str()
            .unwrap_or_default()
            .contains(read_marker),
        "the Read result must carry the file bytes: {read_result}"
    );
    assert_ne!(read_result["is_error"], json!(true));

    assert_ne!(
        write_result["is_error"],
        json!(true),
        "the write succeeded: {write_result}"
    );

    // --- model-facing order is the call order ----------------------------
    let read_at = result_position(&requests[1].body, "toolu_r142_read").unwrap();
    let write_at = result_position(&requests[1].body, "toolu_r142_write").unwrap();
    assert!(
        read_at < write_at,
        "the safe Read was received first and completed before the exclusive \
         Bash could start, so its result must come first ({read_at} < {write_at})"
    );

    // --- the stream frames ------------------------------------------------
    let lines = ndjson(&stdout);
    let assistant_blocks: Vec<&Value> = lines
        .iter()
        .filter(|line| line["type"] == "assistant")
        .flat_map(|line| {
            line["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        })
        .collect();
    let tool_use_ids: Vec<&str> = assistant_blocks
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .filter_map(|block| block["id"].as_str())
        .collect();
    assert_eq!(
        tool_use_ids,
        ["toolu_r142_read", "toolu_r142_write"],
        "the assistant frame keeps the model's block order"
    );

    let line_index = |predicate: &dyn Fn(&Value) -> bool| -> Option<usize> {
        lines.iter().position(|line| predicate(line))
    };
    let read_result_line = line_index(&|line| stream_has_tool_result(line, "toolu_r142_read"))
        .unwrap_or_else(|| panic!("no user frame for the Read result: {stdout:.2000}"));
    let progress_line = line_index(&|line| {
        line["type"] == "tool_progress" && line["tool_use_id"] == "toolu_r142_write"
    })
    .unwrap_or_else(|| {
        panic!("the exclusive Bash call emitted no tool_progress frame: {stdout:.2000}")
    });
    let write_result_line = line_index(&|line| stream_has_tool_result(line, "toolu_r142_write"))
        .unwrap_or_else(|| panic!("no user frame for the Bash result: {stdout:.2000}"));
    assert!(
        read_result_line < progress_line,
        "the Read result is yielded while the exclusive Bash is still queued; \
         its progress frame can only follow ({read_result_line} < {progress_line})"
    );
    assert!(
        progress_line < write_result_line,
        "progress is nonterminal and must precede its own result \
         ({progress_line} < {write_result_line})"
    );
    // Legacy emits progress only for the tools that produce it; a Read has no
    // `tool_progress` frame of its own.
    assert!(
        !lines.iter().any(|line| {
            line["type"] == "tool_progress" && line["tool_use_id"] == "toolu_r142_read"
        }),
        "Read must not gain an invented tool_progress frame: {stdout:.2000}"
    );
    assert_eq!(
        lines.iter().filter(|line| line["type"] == "result").count(),
        1,
        "the run ends with exactly one terminal envelope"
    );
}

// ---------------------------------------------------------------------------
// The streaming-fallback discard fixture
// ---------------------------------------------------------------------------

#[test]
fn a_streaming_fallback_discards_the_failed_attempts_queued_tool() {
    let work = scratch("fallback/work");
    let config = scratch("fallback/config");
    let failed_marker = "r143-failed-attempt";
    let fallback_marker = "r143-fallback-call";
    let (url, rx, handle) = mock(vec![
        // 1. The streaming attempt yields a complete `tool_use` block, then the
        //    connection dies before `message_stop`.
        Reply::sse(truncated_tool_turn(
            "msg_r143_failed",
            &[(
                "toolu_r143_fail",
                "Bash",
                json!({
                    "command": format!("printf '%s' '{failed_marker}' > failed.txt"),
                    "description": "r143 discarded attempt"
                }),
            )],
        )),
        // 2. The non-streaming fallback, carrying the call that must actually
        //    run. Its id differs from the failed attempt's.
        Reply::json(
            blocking_tool_turn(
                "msg_r143_fallback",
                "toolu_r143_ok",
                "Bash",
                &json!({
                    "command": format!("printf '%s' '{fallback_marker}' > ok.txt"),
                    "description": "r143 fallback call"
                }),
            )
            .to_string(),
        ),
        // 3. The turn after the fallback call's result.
        Reply::sse(streamed_text_turn(
            "msg_r143_done",
            "fallback batch finished",
        )),
    ]);

    let output = cli(
        &work,
        &config,
        &url,
        &[
            "-p",
            "streaming fallback",
            "--tools",
            "Bash",
            "--allowed-tools",
            "Bash",
        ],
    );
    let requests = take(rx);
    handle.join().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "the fallback run failed: stdout={stdout:.1600} stderr={stderr:.1000}"
    );
    assert_eq!(
        requests.len(),
        3,
        "stream, non-streaming fallback, then the post-tool turn"
    );
    assert_ne!(
        requests[1].body.get("stream"),
        Some(&json!(true)),
        "request 2 must be the non-streaming fallback: {}",
        requests[1].body
    );

    // --- the failed attempt's call never executed ------------------------
    assert!(
        !work.join("failed.txt").exists(),
        "the discarded streaming call must not have run: {stderr:.800}"
    );
    let written = std::fs::read_to_string(work.join("ok.txt")).unwrap_or_else(|error| {
        panic!(
            "the fallback turn's call did not run ({error}); request 3={}",
            requests[2].body
        )
    });
    assert_eq!(written, fallback_marker);

    // --- and no result for it reached the provider or the stream ---------
    assert!(
        tool_result(&requests[2].body, "toolu_r143_fail").is_none(),
        "no tool_result may be sent for the discarded call: {}",
        requests[2].body
    );
    let (role, result) = tool_result(&requests[2].body, "toolu_r143_ok")
        .unwrap_or_else(|| panic!("the fallback call produced no result: {}", requests[2].body));
    assert_eq!(role, "user");
    assert_ne!(result["is_error"], json!(true), "{result}");

    let lines = ndjson(&stdout);
    assert!(
        !lines
            .iter()
            .any(|line| stream_has_tool_result(line, "toolu_r143_fail")),
        "no tool_result for the discarded call may reach stdout: {stdout:.2000}"
    );
    assert!(
        !lines.iter().any(|line| {
            line["type"] == "assistant"
                && line["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|block| block["type"] == "tool_use" && block["id"] == "toolu_r143_fail")
        }),
        "the failed attempt's assistant message was tombstoned; it must not be emitted: {stdout:.2000}"
    );
    assert!(
        lines
            .iter()
            .any(|line| stream_has_tool_result(line, "toolu_r143_ok")),
        "the fallback call's result must be emitted: {stdout:.2000}"
    );
    assert_eq!(
        lines.iter().filter(|line| line["type"] == "result").count(),
        1,
        "the run ends with exactly one terminal envelope"
    );
}

// ---------------------------------------------------------------------------
// The mid-stream start fixture
// ---------------------------------------------------------------------------

/// Write an SSE response whose connection stays open. No `Content-Length`:
/// the body is delimited by the close that `finish_sse` performs, which is
/// exactly what lets the test hold the turn open between two writes.
fn begin_sse(socket: &mut std::net::TcpStream) {
    write!(
        socket,
        "HTTP/1.1 200 Mocked
Content-Type: text/event-stream
Connection: close

"
    )
    .unwrap();
    socket.flush().unwrap();
}

fn write_chunk(socket: &mut std::net::TcpStream, body: &str) {
    socket.write_all(body.as_bytes()).unwrap();
    socket.flush().unwrap();
}

fn finish_sse(socket: &mut std::net::TcpStream) {
    let _ = socket.shutdown(std::net::Shutdown::Write);
}

/// A plaintext page server for the WebFetch probe.
///
/// It signals `arrived` after the GET's headers have been read, i.e. at the
/// moment the tool really issued its request. The fixture uses that signal as
/// the clock: it can only arrive while the Messages response is still open if
/// the safe call started mid-stream.
fn page_server(marker: &'static str) -> (String, mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("page server binds");
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut socket = accept(&listener, Duration::from_secs(60))
            .expect("the WebFetch probe never reached the page server");
        let _ = read_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK
Content-Type: text/markdown
Content-Length: {}
Connection: close

{}",
            marker.len(),
            marker
        )
        .unwrap();
        socket.flush().unwrap();
        let _ = socket.shutdown(std::net::Shutdown::Both);
        let _ = sender.send(());
    });
    (url, receiver, handle)
}

#[test]
fn truncated_stream_after_safe_tool_admission_never_falls_back_or_duplicates_the_tool() {
    let work = scratch("truncated-webfetch/work");
    let config = scratch("truncated-webfetch/config");
    let legacy_home = work.join("legacy-home");
    std::fs::create_dir_all(&legacy_home).unwrap();
    let read_marker = "r145-truncated-stream-read-result";
    std::fs::write(work.join("note.txt"), read_marker).unwrap();
    let hook_entered = work.join("read-hook-entered");
    let release_hook = work.join("release-read-hook");
    let hook_calls = work.join("read-hook-calls.txt");
    let hook_script = work.join("read-hook.cjs");
    let hook_entered_js = serde_json::to_string(&hook_entered.to_string_lossy()).unwrap();
    let release_hook_js = serde_json::to_string(&release_hook.to_string_lossy()).unwrap();
    let hook_calls_js = serde_json::to_string(&hook_calls.to_string_lossy()).unwrap();
    std::fs::write(
        &hook_script,
        format!(
            "const fs = require('fs');\n\
             const entered = {hook_entered_js};\n\
             const release = {release_hook_js};\n\
             const calls = {hook_calls_js};\n\
             const input = JSON.parse(fs.readFileSync(0, 'utf8'));\n\
             fs.appendFileSync(calls, `${{input.event}}\\n`);\n\
             if (input.event === 'PreToolUse') {{\n\
               fs.writeFileSync(entered, 'entered');\n\
               while (!fs.existsSync(release)) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);\n\
             }}\n\
             console.log(JSON.stringify({{ decision: 'allow' }}));\n"
        ),
    )
    .unwrap();
    std::fs::write(
        config.join("settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Read",
                    "hooks": [{
                        "type": "command",
                        "command": format!("node {}", hook_script.display()),
                        "timeout": 20,
                    }],
                }],
            },
        })
        .to_string(),
    )
    .unwrap();

    let api_done = Arc::new(AtomicBool::new(false));
    let api_listener = TcpListener::bind("127.0.0.1:0").expect("api mock binds");
    api_listener.set_nonblocking(true).unwrap();
    let api_url = format!("http://{}", api_listener.local_addr().unwrap());
    let (server_tx, server_rx) = mpsc::channel::<(Vec<Captured>, bool)>();
    let admitted_id = "toolu_r145_admitted";
    let arguments = json!({"file_path": "note.txt"});
    let mut partial = streamed_message_start("msg_r145_truncated");
    partial.push_str(&streamed_tool_use(0, admitted_id, "Read", &arguments));
    let fallback_call = blocking_tool_turn(
        "msg_r145_duplicate_fallback",
        admitted_id,
        "Read",
        &arguments,
    );
    let api_done_for_server = Arc::clone(&api_done);

    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let Some(mut socket) = accept(&api_listener, Duration::from_secs(10)) else {
            let _ = server_tx.send((captured, false));
            return;
        };
        let body = read_request(&mut socket);
        captured.push(Captured {
            body: serde_json::from_str(&body).expect("request 1 is JSON"),
        });

        // The Read pre-hook is a deterministic admission barrier. It records
        // entry and waits; the server closes SSE before releasing it, so the
        // safe tool then runs while the transport is observing the truncated
        // response. This exercises the same request-replay boundary without
        // relaxing WebFetch's private-network protections for this fixture.
        begin_sse(&mut socket);
        write_chunk(&mut socket, &partial);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_entered.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let admitted_before_eof = hook_entered.exists();
        finish_sse(&mut socket);
        drop(socket);
        if admitted_before_eof {
            std::fs::write(&release_hook, "continue").unwrap();
        }

        // Correct behavior exits after settling the admitted call. If a
        // fallback is incorrectly sent, answer it with the same tool call and
        // answer the resulting post-tool request so the broken CLI also exits
        // and the test can report concrete request and execution counts.
        while !api_done_for_server.load(Ordering::Acquire) {
            let Some(mut socket) = accept(&api_listener, Duration::from_millis(20)) else {
                continue;
            };
            let body = read_request(&mut socket);
            let request: Value = serde_json::from_str(&body).expect("follow-up request is JSON");
            captured.push(Captured { body: request });
            if captured.len() == 2 {
                write_reply(&mut socket, &Reply::json(fallback_call.to_string()));
            } else {
                write_reply(
                    &mut socket,
                    &Reply::sse(streamed_text_turn(
                        "msg_r145_duplicate_done",
                        "duplicate fallback completed",
                    )),
                );
            }
        }
        let _ = server_tx.send((captured, admitted_before_eof));
    });

    let session_id = "d145f5b0-8d6e-4c95-a145-74ef14500001";
    let output = command_with_persistence(work.as_path(), config.as_path(), &api_url, true)
        .env("CLAUDE_CONFIG_DIR", &legacy_home)
        .args([
            "--session-id",
            session_id,
            "-p",
            "read the note",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
        ])
        .output()
        .expect("the codeness binary runs");

    // Signal the API mock before joining it, including on the assertion path
    // below, so the helper cannot strand a worker thread.
    api_done.store(true, Ordering::Release);
    let (requests, admitted_before_eof) = server_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the API mock never stopped");
    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        admitted_before_eof,
        "the safe tool's PreToolUse hook must enter before the truncated stream closes: stdout={stdout:.3000} stderr={stderr:.1200}"
    );
    assert_eq!(
        requests.len(),
        1,
        "a tool admitted by the failed stream must suppress retry/fallback POSTs: {requests:#?}; stdout={stdout:.1200} stderr={stderr:.800}"
    );
    let hook_events = std::fs::read_to_string(&hook_calls).expect("the admitted Read hook ran");
    assert_eq!(hook_events.lines().count(), 1, "the Read hook ran once: {hook_events:?}");
    assert!(
        !output.status.success(),
        "a truncated provider stream reports failure after settlement: stdout={stdout:.1200} stderr={stderr:.800}"
    );

    let saved: Value = serde_json::from_slice(
        &std::fs::read(config.join(format!("data/sessions/{session_id}.json")))
            .expect("the settled session is persisted"),
    )
    .expect("the persisted session is JSON");
    let blocks: Vec<_> = saved["rich_history"]
        .as_array()
        .expect("rich history is persisted")
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .collect();
    assert_eq!(
        blocks
            .iter()
            .filter(|block| {
                block
                    .get("ToolUse")
                    .is_some_and(|call| call["id"] == admitted_id)
            })
            .count(),
        1,
        "the admitted call is persisted exactly once: {saved}"
    );
    assert_eq!(
        blocks
            .iter()
            .filter(|block| {
                block
                    .get("ToolResult")
                    .is_some_and(|result| result["id"] == admitted_id)
            })
            .count(),
        1,
        "the actual tool result is paired exactly once: {saved}"
    );
    let serialized_blocks = serde_json::to_string(&blocks).unwrap();
    assert!(
        serialized_blocks.contains(read_marker),
        "the persisted result contains the real Read output: {saved}"
    );
}

#[test]
fn a_safe_call_starts_while_the_provider_stream_is_still_open() {
    let work = scratch("midstream/work");
    let config = scratch("midstream/config");
    // WebFetch has a domain preflight that would otherwise call out; skip it,
    // exactly like `tests/e2e_r124_webfetch.rs`.
    std::fs::write(
        config.join("settings.json"),
        r#"{"skipWebFetchPreflight": true}"#,
    )
    .unwrap();
    let read_marker = "r144-midstream-read-bytes";
    std::fs::write(work.join("note.txt"), format!("{read_marker}\n")).unwrap();
    let page_marker = "r144-midstream-page-body";
    let write_marker = "r144-midstream-bash-write";
    let (page_url, page_rx, page_handle) = page_server(page_marker);

    let api_listener = TcpListener::bind("127.0.0.1:0").expect("api mock binds");
    api_listener.set_nonblocking(true).unwrap();
    let api_url = format!("http://{}", api_listener.local_addr().unwrap());
    let (server_tx, server_rx) = mpsc::channel::<(Vec<Captured>, bool)>();

    let mut head = streamed_message_start("msg_r144_midstream");
    head.push_str(&streamed_tool_use(
        0,
        "toolu_r144_read",
        "Read",
        &json!({"file_path": "note.txt"}),
    ));
    head.push_str(&streamed_tool_use(
        1,
        "toolu_r144_fetch",
        "WebFetch",
        &json!({"url": format!("{page_url}/page"), "prompt": "what does it say?"}),
    ));
    head.push_str(&streamed_tool_use(
        2,
        "toolu_r144_slow",
        "Bash",
        &json!({
            "command": format!("ping -n 3 127.0.0.1 >/dev/null && printf '%s' '{write_marker}' > written.txt"),
            "description": "r144 slow exclusive call"
        }),
    ));
    let tail = format!(
        "{}{}",
        sse(
            "message_delta",
            &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
                "usage":{"output_tokens":9}}),
        ),
        sse("message_stop", &json!({"type":"message_stop"})),
    );

    let server = thread::spawn(move || {
        let mut captured = Vec::new();
        let mut socket = accept(&api_listener, Duration::from_secs(60))
            .expect("the CLI never reached the messages endpoint");
        let body = read_request(&mut socket);
        captured.push(Captured {
            body: serde_json::from_str(&body).expect("request 1 is JSON"),
        });
        begin_sse(&mut socket);
        write_chunk(&mut socket, &head);
        // The turn stays open until the WebFetch probe arrives (or the probe
        // window closes). A post-turn WebFetch cannot reach the page server
        // during this wait, because the post-turn driver only runs after the
        // rest of this response is written.
        let probe_before_stop = page_rx.recv_timeout(Duration::from_secs(15)).is_ok();
        write_chunk(&mut socket, &tail);
        finish_sse(&mut socket);
        let _ = socket.shutdown(std::net::Shutdown::Both);

        let mut socket = accept(&api_listener, Duration::from_secs(60))
            .expect("the CLI never sent the post-tool request");
        let body = read_request(&mut socket);
        captured.push(Captured {
            body: serde_json::from_str(&body).expect("request 2 is JSON"),
        });
        write_reply(
            &mut socket,
            &Reply::sse(streamed_text_turn(
                "msg_r144_midstream_done",
                "mid-stream batch finished",
            )),
        );
        let _ = server_tx.send((captured, probe_before_stop));
    });

    let output = base_command(&work, &config, &api_url)
        .env("CODENESS_WEB_FETCH_UPGRADE_HTTP_TO_HTTPS", "0")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .args([
            "-p",
            "read, fetch and run slowly",
            "--tools",
            "Read,WebFetch,Bash",
            "--allowed-tools",
            "Read,WebFetch,Bash",
        ])
        .output()
        .expect("the codeness binary runs");
    let (requests, probe_before_stop) = server_rx
        .recv_timeout(Duration::from_secs(120))
        .expect("the mock never finished");
    let _ = server.join();
    let _ = page_handle.join();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        output.status.success(),
        "the mid-stream batch failed: stdout={stdout:.1600} stderr={stderr:.1000}"
    );
    assert_eq!(requests.len(), 2, "one tool round trip is two requests");

    // --- the WebFetch probe proves a safe call ran mid-stream -------------
    assert!(
        probe_before_stop,
        "the safe WebFetch never reached its loopback page while the Messages \
         response was open: the safe group started only after the turn"
    );

    // --- all three calls really ran --------------------------------------
    let (_, read_result) = tool_result(&requests[1].body, "toolu_r144_read")
        .unwrap_or_else(|| panic!("the Read produced no tool_result: {}", requests[1].body));
    assert!(
        read_result["content"]
            .as_str()
            .unwrap_or_default()
            .contains(read_marker),
        "the Read result must carry the file bytes: {read_result}"
    );
    let (_, fetch_result) = tool_result(&requests[1].body, "toolu_r144_fetch")
        .unwrap_or_else(|| panic!("the WebFetch produced no tool_result: {}", requests[1].body));
    assert!(
        fetch_result["content"]
            .as_str()
            .unwrap_or_default()
            .contains(page_marker),
        "the WebFetch result must carry the page body: {fetch_result}"
    );
    let written = std::fs::read_to_string(work.join("written.txt")).unwrap_or_else(|error| {
        panic!(
            "the slow Bash did not write its file ({error}); request 2={}",
            requests[1].body
        )
    });
    assert_eq!(written, write_marker);

    // --- arrival order is preserved --------------------------------------
    let read_at = result_position(&requests[1].body, "toolu_r144_read").unwrap();
    let fetch_at = result_position(&requests[1].body, "toolu_r144_fetch").unwrap();
    let slow_at = result_position(&requests[1].body, "toolu_r144_slow").unwrap();
    assert!(
        read_at < fetch_at && fetch_at < slow_at,
        "results keep the model's call order ({read_at}, {fetch_at}, {slow_at})"
    );

    // --- the stream: the safe results precede the exclusive call ----------
    let lines = ndjson(&stdout);
    let line_index = |predicate: &dyn Fn(&Value) -> bool| -> Option<usize> {
        lines.iter().position(|line| predicate(line))
    };
    let read_line = line_index(&|line| stream_has_tool_result(line, "toolu_r144_read"))
        .unwrap_or_else(|| panic!("no user frame for the Read result: {stdout:.3000}"));
    let fetch_line = line_index(&|line| stream_has_tool_result(line, "toolu_r144_fetch"))
        .unwrap_or_else(|| panic!("no user frame for the WebFetch result: {stdout:.3000}"));
    let progress_line = line_index(&|line| {
        line["type"] == "tool_progress" && line["tool_use_id"] == "toolu_r144_slow"
    })
    .unwrap_or_else(|| panic!("the slow Bash emitted no tool_progress frame: {stdout:.3000}"));
    let slow_line = line_index(&|line| stream_has_tool_result(line, "toolu_r144_slow"))
        .unwrap_or_else(|| panic!("no user frame for the Bash result: {stdout:.3000}"));
    assert!(
        read_line < progress_line && fetch_line < progress_line,
        "both safe results are yielded before the exclusive call starts \
         ({read_line}, {fetch_line} < {progress_line})"
    );
    assert!(
        progress_line < slow_line,
        "progress is nonterminal and precedes its own result ({progress_line} < {slow_line})"
    );
    assert!(
        !lines.iter().any(|line| line["type"] == "tool_progress"
            && (line["tool_use_id"] == "toolu_r144_read"
                || line["tool_use_id"] == "toolu_r144_fetch")),
        "Read/WebFetch must not gain invented tool_progress frames: {stdout:.3000}"
    );
    assert_eq!(
        lines.iter().filter(|line| line["type"] == "result").count(),
        1,
        "the run ends with exactly one terminal envelope"
    );
}

// ---------------------------------------------------------------------------
// The cancel fixture
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows_interrupt {
    use super::*;
    use std::{os::windows::process::CommandExt, process::Stdio};

    /// `CREATE_NEW_PROCESS_GROUP`: required for `CTRL_BREAK_EVENT` to be routed
    /// to the child instead of every process on the console.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    /// `CTRL_BREAK_EVENT`. The console control handler maps it to the same
    /// `ShutdownReason::Interrupt` as Ctrl+C (`rust/lifecycle.rs:70-87`).
    const CTRL_BREAK_EVENT: u32 = 1;

    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
    }

    fn drain_child_output(
        child: &mut std::process::Child,
    ) -> (
        mpsc::Receiver<std::io::Result<Vec<u8>>>,
        mpsc::Receiver<std::io::Result<Vec<u8>>>,
    ) {
        fn capture(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let mut bytes = Vec::new();
                let result = stream.read_to_end(&mut bytes).map(|_| bytes);
                let _ = sender.send(result);
            });
            receiver
        }
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        // The marker can only appear after the child has emitted startup and
        // assistant frames. Keep both pipes draining while waiting for it so
        // pipe capacity cannot become an accidental execution barrier.
        (capture(stdout), capture(stderr))
    }

    fn wait_with_drained_output(
        mut child: std::process::Child,
        drains: (
            mpsc::Receiver<std::io::Result<Vec<u8>>>,
            mpsc::Receiver<std::io::Result<Vec<u8>>>,
        ),
    ) -> std::process::Output {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut timed_out = false;
        let status = 'wait: loop {
            if let Some(status) = child.try_wait().expect("the interrupted child's status") {
                break status;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                child.kill().expect("kill the child after its exit deadline");
                let kill_deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Some(status) = child.try_wait().expect("the killed child's status") {
                        break 'wait status;
                    }
                    assert!(Instant::now() < kill_deadline, "the timed-out child did not exit after kill");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            thread::sleep(Duration::from_millis(5));
        };
        let stdout = drains.0.recv_timeout(Duration::from_secs(5))
            .expect("stdout remained open after the child's exit deadline")
            .expect("capture child stdout");
        let stderr = drains.1.recv_timeout(Duration::from_secs(5))
            .expect("stderr remained open after the child's exit deadline")
            .expect("capture child stderr");
        assert!(
            !timed_out,
            "CTRL_BREAK did not stop the CLI within 30 seconds; it was killed: stdout={} stderr={}",
            String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr)
        );
        std::process::Output { status, stdout, stderr }
    }

    #[test]
    fn cancelling_a_post_tool_hook_preserves_the_completed_write_and_stops_queued_work() {
        let work = scratch("interrupt-post-tool-hook/work");
        let config = scratch("interrupt-post-tool-hook/config");
        let legacy_home = work.join("legacy-home");
        std::fs::create_dir_all(&legacy_home).unwrap();
        let written_path = work.join("written.txt");
        let hook_entered = work.join("post-write-hook-entered");
        let hook_log = work.join("post-write-hook.jsonl");
        let hook_script = work.join("post-write-hook.cjs");
        let written_path_js = serde_json::to_string(&written_path.to_string_lossy()).unwrap();
        let hook_entered_js = serde_json::to_string(&hook_entered.to_string_lossy()).unwrap();
        let hook_log_js = serde_json::to_string(&hook_log.to_string_lossy()).unwrap();
        let marker = "r146-write-completed-before-post-hook-interrupt";
        std::fs::write(
            &hook_script,
            format!(
                "const fs = require('fs');\n\
                 const input = JSON.parse(fs.readFileSync(0, 'utf8'));\n\
                 fs.appendFileSync({hook_log_js}, JSON.stringify({{\n\
                   event: input.event, call_id: input.call_id, result: input.tool_input,\n\
                   written: fs.readFileSync({written_path_js}, 'utf8')\n\
                 }}) + '\\n');\n\
                 fs.writeFileSync({hook_entered_js}, 'entered after the Write completed');\n\
                 while (true) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);\n"
            ),
        )
        .unwrap();
        std::fs::write(
            config.join("settings.json"),
            json!({
                "hooks": {
                    "PostToolUse": [{
                        "matcher": "Write",
                        "hooks": [{
                            "type": "command",
                            "command": format!("node \"{}\"", hook_script.display()),
                            "timeout": 20,
                        }],
                    }],
                },
            })
            .to_string(),
        )
        .unwrap();
        let completed_id = "toolu_r146_interrupt_written";
        let queued_id = "toolu_r146_interrupt_queued";
        let completed_input = json!({"file_path":"written.txt", "content":marker});
        let queued_input = json!({"file_path":"must-not-exist.txt", "content":"unexecuted"});
        let first_reply = Reply::sse(streamed_tool_turn(
            "msg_r146_interrupt_post_hook",
            &[
                (completed_id, "Write", completed_input.clone()),
                (queued_id, "Write", queued_input.clone()),
            ],
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("post-hook interrupt mock binds");
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let Some(mut socket) = accept(&listener, Duration::from_secs(30)) else {
                return requests;
            };
            requests.push(read_request(&mut socket));
            write_reply(&mut socket, &first_reply);
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        requests.push(read_request(&mut socket));
                        write_reply(
                            &mut socket,
                            &Reply::sse(streamed_text_turn(
                                "msg_r146_unexpected_after_interrupt",
                                "unexpected continuation after cancellation",
                            )),
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if done_rx.recv_timeout(Duration::from_millis(10)).is_ok() {
                            break;
                        }
                    }
                    Err(error) => panic!("post-hook interrupt mock accept failed: {error}"),
                }
            }
            requests
        });
        let session_id = "d146f5b0-8d6e-4c95-a146-74ef14600002";
        let mut child = command_with_persistence(&work, &config, &address, true)
            .env("CLAUDE_CONFIG_DIR", &legacy_home)
            .args([
                "--session-id",
                session_id,
                "-p",
                "write both files",
                "--tools",
                "Write",
                "--allowed-tools",
                "Write",
            ])
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .expect("the codeness binary spawns");
        let drains = drain_child_output(&mut child);

        // The hook publishes this marker only after it has read the completed
        // file and the successful result. Waiting on it fixes the cancellation
        // boundary at a real side effect, without a timing-dependent sleep.
        let deadline = Instant::now() + Duration::from_secs(15);
        while !hook_entered.exists() && Instant::now() < deadline {
            if child.try_wait().expect("child status").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let entered_before_cancel = hook_entered.exists();
        let sent = if entered_before_cancel {
            unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) }
        } else {
            0
        };
        if sent == 0 {
            // Retire the child before asserting a failed setup, so a missing
            // hook marker cannot strand the fixture's blocking hook.
            let _ = child.kill();
        }
        let output = wait_with_drained_output(child, drains);
        let _ = done_tx.send(());
        let requests = server.join().expect("post-hook interrupt mock exits");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            entered_before_cancel,
            "the completed Write must reach its blocking post-hook before cancellation: stdout={stdout:.2000} stderr={stderr:.1000}"
        );
        assert_ne!(sent, 0, "CTRL_BREAK_EVENT could not reach the child's group");
        assert!(
            !output.status.success(),
            "cancellation must be returned: stdout={stdout:.2000} stderr={stderr:.1000}"
        );
        assert_eq!(
            requests.len(), 1,
            "cancelling after a real side effect must not replay the provider request: stdout={stdout:.2000} stderr={stderr:.1000}"
        );
        assert_eq!(std::fs::read_to_string(&written_path).unwrap(), marker);
        assert!(
            !work.join("must-not-exist.txt").exists(),
            "the second Write must stay unexecuted after cancellation"
        );
        let observations = ndjson(&std::fs::read_to_string(&hook_log).expect("post-hook log"));
        assert_eq!(observations.len(), 1, "the post-hook executes only once");
        assert_eq!(observations[0]["event"], "PostToolUse");
        assert_eq!(observations[0]["call_id"], completed_id);
        assert_eq!(observations[0]["written"], marker);
        assert_eq!(observations[0]["result"]["is_error"], false);

        let saved: Value = serde_json::from_slice(
            &std::fs::read(config.join(format!("data/sessions/{session_id}.json")))
                .expect("the completed Write must be persisted despite cancellation"),
        )
        .expect("the settled session is JSON");
        let blocks: Vec<_> = saved["rich_history"]
            .as_array()
            .expect("rich history is persisted")
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .collect();
        let lines = ndjson(&stdout);
        for (id, input) in [(completed_id, &completed_input), (queued_id, &queued_input)] {
            let calls: Vec<_> = blocks
                .iter()
                .filter_map(|block| block.get("ToolUse"))
                .filter(|call| call["id"] == id)
                .collect();
            assert_eq!(calls.len(), 1, "original call pairing for {id}: {saved}");
            assert_eq!(calls[0]["name"], "Write");
            assert_eq!(&calls[0]["input"], input, "the original input survives: {saved}");
            let results: Vec<_> = blocks
                .iter()
                .filter_map(|block| block.get("ToolResult"))
                .filter(|result| result["id"] == id)
                .collect();
            assert_eq!(results.len(), 1, "durable result pairing for {id}: {saved}");
            let wire_results: Vec<_> = lines
                .iter()
                .flat_map(|line| line["message"]["content"].as_array().into_iter().flatten())
                .filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
                .collect();
            assert_eq!(wire_results.len(), 1, "SDK result pairing for {id}: {stdout}");
            assert_eq!(wire_results[0]["content"], results[0]["content"]);
            if id == completed_id {
                assert_eq!(results[0]["is_error"], false, "the actual Write succeeded: {saved}");
                assert_ne!(wire_results[0]["is_error"], true);
                assert_eq!(results[0]["content"], "File created successfully at: written.txt");
            } else {
                assert_eq!(results[0]["is_error"], true);
                assert_eq!(wire_results[0]["is_error"], true);
                assert!(
                    results[0]["content"].as_str().unwrap_or_default().contains("not executed"),
                    "the queued call must be recorded as unexecuted: {saved}"
                );
            }
        }
    }

    #[test]
    fn an_interrupted_batch_preserves_the_started_result_and_marks_queued_calls_unexecuted() {
        let work = scratch("interrupt/work");
        let config = scratch("interrupt/config");
        let legacy_home = work.join("legacy-home");
        std::fs::create_dir_all(&legacy_home).unwrap();
        let started_path = work.join("started.txt");
        let slow_marker = "r142-interrupt-slow";
        let queued_marker = "r142-interrupt-queued";
        // The exclusive first call keeps the second one queued: the executor
        // may not start `Write` while `Bash` is executing.
        let slow = Reply::sse(streamed_tool_turn(
            "msg_r142_interrupt",
            &[
                (
                    "toolu_r142_slow",
                    "Bash",
                    json!({
                        "command": format!("printf '%s' 'started' > started.txt; ping -n 30 127.0.0.1 >/dev/null; printf '%s' '{slow_marker}' > slow.txt"),
                        "description": "r142 interrupt slow"
                    }),
                ),
                (
                    "toolu_r142_queued",
                    "Write",
                    json!({"file_path": "queued.txt", "content": queued_marker}),
                ),
            ],
        ));
        let final_reply = Reply::sse(streamed_text_turn(
            "msg_r142_interrupt_done",
            "never reached",
        ));

        let listener = TcpListener::bind("127.0.0.1:0").expect("interrupt mock binds");
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (captured_tx, captured_rx) = mpsc::channel::<Vec<Captured>>();
        let (first_tx, first_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut captured = Vec::new();
            // The first turn is mandatory: the test cannot interrupt a run that
            // never asked the model for tools.
            let Some(mut socket) = accept(&listener, Duration::from_secs(60)) else {
                let _ = captured_tx.send(captured);
                return;
            };
            let body = read_request(&mut socket);
            captured.push(Captured {
                body: serde_json::from_str(&body).expect("first request is JSON"),
            });
            write_reply(&mut socket, &slow);
            let _ = first_tx.send(());
            // A second request means the batch ran to completion: capture and
            // answer it so the child can exit instead of hanging on retries.
            if let Some(mut socket) = accept(&listener, Duration::from_secs(8)) {
                let body = read_request(&mut socket);
                if let Ok(body) = serde_json::from_str(&body) {
                    captured.push(Captured { body });
                }
                write_reply(&mut socket, &final_reply);
            }
            let _ = captured_tx.send(captured);
        });

        let mut child = base_command(&work, &config, &url)
            .env("CLAUDE_CONFIG_DIR", &legacy_home)
            .args([
                "-p",
                "interrupt me",
                "--tools",
                "Bash,Write",
                "--allowed-tools",
                "Bash,Write",
            ])
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .expect("the codeness binary spawns");
        let drains = drain_child_output(&mut child);

        first_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the mock never served the tool turn");
        // Confirm the shell has really started before interrupting it. The
        // trailing write stays behind the long-running command below.
        let deadline = Instant::now() + Duration::from_secs(15);
        while !started_path.exists() && Instant::now() < deadline {
            if child.try_wait().expect("child status").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let started_before_cancel = started_path.exists();
        let sent = if started_before_cancel {
            unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) }
        } else {
            0
        };
        if sent == 0 {
            let _ = child.kill();
        }

        let output = wait_with_drained_output(child, drains);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let requests = captured_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the mock never finished");
        let _ = server.join();
        assert!(
            started_before_cancel,
            "the shell must start before cancellation: stdout={stdout:.1200} stderr={stderr:.800}"
        );
        assert_ne!(
            sent, 0,
            "CTRL_BREAK_EVENT could not be delivered to the child's group"
        );

        // --- the queued call never ran ---------------------------------------
        assert!(
            !work.join("queued.txt").exists(),
            "the queued Write must not have started after the interrupt: {stderr:.800}"
        );
        assert!(
            !work.join("slow.txt").exists(),
            "the interrupted Bash must not have completed its trailing write: {stderr:.800}"
        );

        // --- started work keeps its result; queued work is never claimed done --
        assert_eq!(
            requests.len(),
            1,
            "an interrupted batch must not send a second provider request: \
             stdout={stdout:.1200} stderr={stderr:.800}"
        );
        let lines = ndjson(&stdout);
        for id in ["toolu_r142_slow", "toolu_r142_queued"] {
            let results: Vec<_> = lines
                .iter()
                .filter(|line| line["type"] == "user")
                .flat_map(|line| line["message"]["content"].as_array().into_iter().flatten())
                .filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
                .collect();
            assert_eq!(results.len(), 1, "exactly one settled result for {id}: {stdout:.2000}");
            let content = results[0]["content"].as_str().expect("text tool result");
            if id == "toolu_r142_queued" {
                assert_eq!(results[0]["is_error"], true);
                assert!(
                    content.contains("not executed"),
                    "the queued call must explicitly report non-execution: {stdout:.2000}"
                );
            } else {
                assert!(!content.is_empty(), "the started shell returns its real result");
                assert!(
                    !content.contains("not executed") && !content.contains("The user doesn't want to proceed"),
                    "a started call must not be replaced by a synthetic rejection: {stdout:.2000}"
                );
            }
        }
        assert!(
            !output.status.success(),
            "a cancelled run reports failure, not success: stdout={stdout:.800}"
        );
    }
}
