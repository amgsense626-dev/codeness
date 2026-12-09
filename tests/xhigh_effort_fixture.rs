//! Capture real CLI requests so effort entry points cannot silently discard xhigh.

mod support;

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn read_body(socket: &mut TcpStream) -> (bool, Vec<u8>) {
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let count = socket.read(&mut chunk).expect("read fixture request");
        assert!(count > 0, "request ended before its declared body");
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(header) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let offset = header + 4;
            let headers = String::from_utf8_lossy(&bytes[..header]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |length| length.trim().parse().unwrap());
            if bytes.len() >= offset + length {
                return (
                    headers.starts_with("post "),
                    bytes[offset..offset + length].to_vec(),
                );
            }
        }
    }
}

fn provider(format: &str) -> (String, mpsc::Receiver<Value>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (send, receive) = mpsc::channel();
    let responses = format == "openai-responses";
    let anthropic = format == "anthropic";
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let (mut socket, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "CLI did not reach the fixture provider"
                    );
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("accept fixture request: {error}"),
            };
            // Windows accepts inherit the listener's nonblocking mode. The
            // bounded body reader below expects blocking reads with a timeout.
            socket.set_nonblocking(false).unwrap();
            let (post, body) = read_body(&mut socket);
            // Model-limit discovery is allowed before the actual completion.
            let (reply, content_type) = if post {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let streaming = request["stream"] == true;
                send.send(request).unwrap();
                let completed = if anthropic {
                    json!({"id":"msg-xhigh", "type":"message", "role":"assistant",
                        "content":[{"type":"text", "text":"xhigh reached the provider"}],
                        "stop_reason":"end_turn", "usage":{"input_tokens":10,"output_tokens":5}
                    })
                } else if responses {
                    json!({"id":"resp-xhigh", "status":"completed", "output":[
                        {"type":"message", "role":"assistant", "content":[
                            {"type":"output_text", "text":"xhigh reached the provider"}
                        ]}
                    ]})
                } else {
                    json!({"choices":[{"message":{"role":"assistant", "content":"xhigh reached the provider"}, "finish_reason":"stop"}]})
                };
                if streaming {
                    let stream = if anthropic {
                        [
                            json!({"type":"message_start", "message":{
                                "id":"msg-xhigh", "role":"assistant", "content":[],
                                "usage":{"input_tokens":10,"output_tokens":0}
                            }}),
                            json!({"type":"content_block_start", "index":0,
                                "content_block":{"type":"text","text":""}}),
                            json!({"type":"content_block_delta", "index":0,
                                "delta":{"type":"text_delta","text":"xhigh reached the provider"}}),
                            json!({"type":"content_block_stop", "index":0}),
                            json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"},
                                "usage":{"output_tokens":5}}),
                            json!({"type":"message_stop"}),
                        ]
                        .iter()
                        .map(|event| {
                            format!(
                                "event: {}\ndata: {event}\n\n",
                                event["type"].as_str().unwrap()
                            )
                        })
                        .collect::<String>()
                    } else if responses {
                        let event = json!({"type":"response.completed", "response":completed});
                        format!("data: {event}\n\n")
                    } else {
                        let event = json!({"choices":[{"index":0,"delta":{"role":"assistant", "content":"xhigh reached the provider"},"finish_reason":"stop"}]});
                        format!("data: {event}\n\ndata: [DONE]\n\n")
                    };
                    (stream, "text/event-stream")
                } else {
                    (completed.to_string(), "application/json")
                }
            } else {
                (json!({"data":[]}).to_string(), "application/json")
            };
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            socket.flush().unwrap();
            if post {
                return;
            }
        }
    });
    (url, receive, worker)
}

fn command(root: &Path, url: &str, format: &str, mode: &str, model: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command.env_clear();
    for key in [
        "SystemRoot",
        "WINDIR",
        "PATH",
        "PATHEXT",
        "COMSPEC",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .current_dir(root)
        .env("USERPROFILE", root)
        .env("HOME", root)
        .env("CODENESS_CONFIG_DIR", root.join("config"))
        .env("CODENESS_API_KEY", "local-fixture-key")
        .env("CODENESS_MAX_RETRIES", "0")
        .env("API_TIMEOUT_MS", "10000")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
        .env("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0")
        .env("CODENESS_CHAT_EFFORT_MODE", mode)
        .args(["--api-format", format, "--base-url", url, "--model", model])
        .args(["-p", "--no-session-persistence"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn xhigh_cli_env_and_settings_reach_real_chat_and_responses_requests() {
    for (format, mode) in [
        ("openai", "auto"),
        ("openai", "standard"),
        ("openai-responses", "auto"),
    ] {
        for source in ["cli", "env", "settings"] {
            let root = support::tempdir();
            let (url, captured, worker) = provider(format);
            let mut command = command(root.path(), &url, format, mode, "fixture-xhigh");
            match source {
                "cli" => {
                    command.args(["--effort", "XHIGH"]);
                }
                "env" => {
                    command.env("CLAUDE_CODE_EFFORT_LEVEL", " XHIGH ");
                }
                "settings" => {
                    command.args(["--settings", r#"{"effortLevel":"xhigh"}"#]);
                }
                _ => unreachable!(),
            }
            let output = command.arg("verify explicit effort").output().unwrap();
            assert!(
                output.status.success(),
                "{format}/{mode}/{source}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let wire = captured
                .recv_timeout(Duration::from_secs(2))
                .expect("captured actual HTTP JSON");
            worker.join().unwrap();
            let sent = if format == "openai-responses" {
                &wire["reasoning"]["effort"]
            } else {
                &wire["reasoning_effort"]
            };
            assert_eq!(sent, "xhigh", "{format}/{mode}/{source}: {wire}");
            assert_eq!(wire["model"], "fixture-xhigh");
            assert!(String::from_utf8_lossy(&output.stdout).contains("xhigh reached the provider"));
        }
    }
}

#[test]
fn xhigh_cli_env_and_settings_translate_to_anthropic_supported_effort() {
    for (model, expected) in [
        ("claude-opus-4-6", Some("max")),
        ("claude-sonnet-4-6", Some("high")),
        ("claude-sonnet-4-5", None),
    ] {
        for source in ["cli", "env", "settings"] {
            let root = support::tempdir();
            let (url, captured, worker) = provider("anthropic");
            let mut command = command(root.path(), &url, "anthropic", "auto", model);
            match source {
                "cli" => {
                    command.args(["--effort", "xhigh"]);
                }
                "env" => {
                    command.env("CLAUDE_CODE_EFFORT_LEVEL", "xhigh");
                }
                "settings" => {
                    command.args(["--settings", r#"{"effortLevel":"xhigh"}"#]);
                }
                _ => unreachable!(),
            }
            let output = command.arg("verify translated effort").output().unwrap();
            assert!(
                output.status.success(),
                "{model}/{source}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let wire = captured
                .recv_timeout(Duration::from_secs(2))
                .expect("captured actual Anthropic HTTP JSON");
            worker.join().unwrap();
            assert_eq!(
                wire.pointer("/output_config/effort")
                    .and_then(Value::as_str),
                expected,
                "{model}/{source}: {wire}"
            );
            assert_eq!(wire["model"], model);
            assert!(String::from_utf8_lossy(&output.stdout).contains("xhigh reached the provider"));
        }
    }
}
