use super::*;

const MODEL: &str = "compat/flash-effort-fixture";

fn fixture(tag: &str, url: &str) -> (PathBuf, PathBuf) {
    let (cwd, config) = trusted_tui_scratch(tag);
    let path = config.join("config.json");
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    doc["current_provider_id"] = "gateway".into();
    doc["providers"] = serde_json::json!([{"id":"gateway", "name":"Fixture Chat", "api_format":"openai", "model":MODEL, "base_url":url, "api_key_env":"CODENESS_FIXTURE_KEY"}]);
    std::fs::write(path, serde_json::to_vec(&doc).unwrap()).unwrap();
    (cwd, config)
}

fn start(cwd: &Path, config: &Path, extra: &[&str], mode: &str) -> (PtySession, ResizeCapture) {
    start_with_env(cwd, config, extra, mode, &[])
}

fn start_with_env(
    cwd: &Path,
    config: &Path,
    extra: &[&str],
    mode: &str,
    vars: &[(&str, &str)],
) -> (PtySession, ResizeCapture) {
    let mut overrides = vec![
        ("CODENESS_FIXTURE_KEY", "sk-local-only"),
        ("CODENESS_MAX_RETRIES", "0"),
        ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ("HTTP_PROXY", "http://127.0.0.1:9"),
        ("HTTPS_PROXY", "http://127.0.0.1:9"),
        ("ALL_PROXY", "http://127.0.0.1:9"),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("CLAUDE_CODE_EXTRA_BODY", "{}"),
        ("CLAUDE_CODE_EFFORT_LEVEL", ""),
        ("MAX_THINKING_TOKENS", ""),
        ("CLAUDE_CODE_DISABLE_THINKING", "0"),
        ("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "0"),
        ("CODENESS_CHAT_EFFORT_MODE", mode),
    ];
    overrides.extend_from_slice(vars);
    let env = isolated_env_with(config, cwd, &overrides);
    let exe = binary();
    let exe = exe.to_string_lossy();
    let mut args = vec![exe.as_ref()];
    args.extend_from_slice(extra);
    let size = PtySize::new(110, 28).unwrap();
    let session =
        PtySession::spawn_with_env(&command_line(&args), cwd, size, env.as_deref()).unwrap();
    (session, ResizeCapture::new(size))
}

fn reply(text: &str) -> ScriptedReply {
    ScriptedReply::ok(
        serde_json::json!({"choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]}),
    )
}

fn effort_in_footer(view: &str, label: &str) -> bool {
    // The right-hand group names the effective level beside the model; a
    // permission/status label may share its row. Detailed requested/budget
    // wording belongs to /effort status and is checked there.
    let compact = match label {
        "on (provider-set effort)" => "on",
        "custom request" => "custom",
        other => other
            .split_once(" requested")
            .map_or(other, |(level, _)| level),
    };
    view.lines()
        .rev()
        .take_while(|row| !row.trim_start().starts_with('❯'))
        .any(|row| {
            let Some(identity) = row.trim_end().strip_suffix(&format!(" {compact}")) else {
                return false;
            };
            let model = identity.rsplit(' ').next().unwrap_or_default();
            !model.is_empty()
                && compact_footer_context(row, &format!("{model} {compact}")).is_some()
        })
}

#[test]
fn compact_footer_effort_matching_keeps_the_exact_effective_level() {
    for (label, compact) in [
        ("high requested", "high"),
        ("xhigh requested", "xhigh"),
        ("low requested · 2048 token budget", "low"),
        ("on (provider-set effort)", "on"),
        ("custom request", "custom"),
        ("auto", "auto"),
        ("off", "off"),
    ] {
        for left in [
            "               ",
            "  Ready · ? for shortcuts          ",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)  ",
        ] {
            let view = format!("❯\n{left}—% ~200k  {MODEL} {compact}");
            assert!(effort_in_footer(&view, label), "{label}: {view}");
            let different = if compact == "high" { "xhigh" } else { "high" };
            assert!(
                !effort_in_footer(&view, &format!("{different} requested")),
                "{view}"
            );
        }
    }
    for obsolete in [
        "—% 200k  model high\n❯\nReady · ? for shortcuts",
        "❯\nReady · ? for shortcuts\n—% ~200k              model high",
        "❯\nReady · ? for shortcuts\n—% ~200k model high",
        "❯\nReady · ? for shortcuts\nmodel high",
        "❯\nReady · ? for shortcuts\nnot-a-percent% ~200k  model high",
        "❯\nReady · ? for shortcuts\n上下文 —% ~200k  model high",
    ] {
        assert!(!effort_in_footer(obsolete, "high requested"), "{obsolete}");
    }
}

fn footer(session: &mut PtySession, cap: &mut ResizeCapture, label: &str) {
    cap.wait(session, &format!("effort footer: {label}"), |v| {
        effort_in_footer(v, label) && composer_row(v, '❯', "")
    });
}

fn submit(session: &mut PtySession, cap: &mut ResizeCapture, text: &str) {
    session.write_input(text.as_bytes()).unwrap();
    cap.wait(session, text, |view| composer_row(view, '❯', text));
    session.write_input(b"\r").unwrap();
}

fn live_request(
    provider: &ScriptedProvider,
    session: &mut PtySession,
    cap: &mut ResizeCapture,
    phase: &str,
) -> serde_json::Value {
    serde_json::from_slice(&provider.next_request(session, &mut cap.bytes, phase)).unwrap()
}

fn request(provider: &ScriptedProvider) -> serde_json::Value {
    let bytes = provider
        .requests
        .recv_timeout(Duration::from_secs(15))
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn fields(body: &serde_json::Value, level: Option<&str>, enabled: bool) {
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["enable_thinking"], enabled);
    assert_eq!(
        body.get("reasoning_effort"),
        level.map(serde_json::Value::from).as_ref()
    );
    assert!(body.get("thinking_budget").is_none());
}

fn exit(session: &mut PtySession, cap: ResizeCapture) {
    let (bytes, code) = quit_with_exit_command(session, cap.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
}

#[test]
fn repeated_hi_renders_one_question_and_one_answer_per_chat_request() {
    const ANSWER: &str = "Hi! What can I help you with?";
    let provider = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![reply(ANSWER), reply(ANSWER)],
    );
    let (cwd, config) = fixture("chat-greeting", &provider.address);
    let (mut session, mut cap) = start(&cwd, &config, &["--effort", "high"], "auto");
    cap.wait(&mut session, "initial composer", |view| {
        view.contains(PROMPT_FOOTER)
    });

    for round in 1..=2 {
        session.write_input(b"hi\r").unwrap();
        let sent = request(&provider);
        assert_eq!(sent["reasoning_effort"], "high");
        let user = sent["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(user["role"], "user");
        assert!(
            user["content"]
                .as_array()
                .unwrap()
                .iter()
                .any(|part| part["text"] == "hi")
        );

        cap.wait(&mut session, "answered greeting", |view| {
            view.matches(ANSWER).count() >= round && view.contains(PROMPT_FOOTER)
        });
        // Typing a draft forces the same idle repaint that used to echo the entire turn.
        session.write_input(b"x").unwrap();
        let view = cap.wait(&mut session, "idle editor accepted the draft", |view| {
            composer_row(view, '❯', "x")
        });
        let questions = view
            .lines()
            .filter(|row| composer_row(row, '❯', "hi"))
            .count();
        assert_eq!(questions, round, "{view}");
        assert_eq!(view.matches(ANSWER).count(), round, "{view}");
        session.write_input(b"\x7f").unwrap();
        cap.wait(&mut session, "draft removed", |view| {
            composer_row(view, '❯', "")
        });
    }
    exit(&mut session, cap);
    assert_no_prompt_request(&provider, "after two greetings");
}

#[test]
fn chat_effort_tracks_real_requests_restarts_and_disabled_mode() {
    let tags = [
        "low",
        "medium",
        "high",
        "restart",
        "max",
        "xhigh",
        "restart-xhigh",
        "none",
        "auto",
        "disabled",
    ];
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        tags.iter()
            .map(|s| reply(&format!("REPLY-{s}-END")))
            .collect(),
    );
    let (cwd, config) = fixture("chat-effort-levels", &server.address);
    let (mut session, mut cap) = start(&cwd, &config, &[], "auto");
    footer(&mut session, &mut cap, "auto");
    for (tag, level, enabled) in [
        ("low", Some("low"), true),
        ("medium", Some("medium"), true),
        ("high", Some("high"), true),
        ("restart", Some("high"), true),
        ("max", Some("max"), true),
        ("xhigh", Some("xhigh"), true),
        ("restart-xhigh", Some("xhigh"), true),
        ("none", None, false),
        ("auto", None, true),
        ("disabled", None, false),
    ] {
        let label = level
            .map(|s| format!("{s} requested"))
            .unwrap_or_else(|| if enabled { "auto".into() } else { "off".into() });
        if matches!(tag, "restart" | "restart-xhigh" | "disabled") {
            exit(&mut session, cap);
            let args: &[&str] = if matches!(tag, "restart" | "restart-xhigh") {
                &[]
            } else {
                &["--effort", "high", "--thinking", "disabled"]
            };
            (session, cap) = start(&cwd, &config, args, "auto");
            footer(&mut session, &mut cap, &label);
        } else {
            session
                .write_input(format!("/effort {tag}\r").as_bytes())
                .unwrap();
            let notice = if tag == "auto" {
                "Effort level set to auto".into()
            } else {
                format!("Set effort level to {tag}")
            };
            cap.wait(&mut session, "applied command and effective footer", |v| {
                v.contains(&notice) && effort_in_footer(v, &label)
            });
        }
        session
            .write_input(format!("HTML prompt {tag}\r").as_bytes())
            .unwrap();
        fields(&request(&server), level, enabled);
        cap.wait(&mut session, "idle after answer", |v| {
            v.contains(&format!("REPLY-{tag}-END")) && effort_in_footer(v, &label)
        });
    }
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after the effort matrix");
}

#[test]
fn chat_effort_rejection_retries_before_output_and_remembers_the_model() {
    let bad = ScriptedReply {
        status: "400 Bad Request",
        request_id: None,
        body: serde_json::json!({"error":{"type":"invalid_request_error","param":"reasoning_effort","code":"unsupported_parameter","message":"Unknown parameter: reasoning_effort"}}),
    };
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![
            bad,
            reply("FIRST-FINISHED"),
            reply("SECOND-FINISHED"),
            reply("MANUAL-FINISHED"),
        ],
    );
    let (cwd, config) = fixture("chat-effort-fallback", &server.address);
    let (mut session, mut cap) = start(&cwd, &config, &["--effort", "high"], "auto");
    footer(&mut session, &mut cap, "high requested");
    session.write_input(b"make html\r").unwrap();
    let mut original = request(&server);
    fields(&original, Some("high"), true);
    let fallback = request(&server);
    original.as_object_mut().unwrap().remove("reasoning_effort");
    assert_eq!(fallback, original, "only the rejected field may change");
    wait_for_chat_reply(
        &mut session,
        &mut cap,
        "FIRST-FINISHED",
        "on (provider-set effort)",
    );
    session.write_input(b"/effort status\r").unwrap();
    cap.wait(&mut session, "truthful status", |v| {
        v.contains("No level is sent")
    });
    session.write_input(b"second check\r").unwrap();
    fields(&request(&server), None, true);
    cap.wait(&mut session, "second success", |v| {
        v.contains("SECOND-FINISHED") && effort_in_footer(v, "on (provider-set effort)")
    });
    exit(&mut session, cap);
    let (mut session, mut cap) = start(&cwd, &config, &["--effort", "medium"], "toggle-only");
    footer(&mut session, &mut cap, "on (provider-set effort)");
    session.write_input(b"known switch-only gateway\r").unwrap();
    fields(&request(&server), None, true);
    cap.wait(&mut session, "manual switch-only", |v| {
        v.contains("MANUAL-FINISHED")
    });
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after fallback");
}

#[test]
fn chat_effort_config_applies_immediately_and_shortcut_is_session_local() {
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![
            reply("CONFIG-OFF"),
            reply("SHORTCUT-ON"),
            reply("RESTART-OFF"),
        ],
    );
    let (cwd, config) = fixture("chat-effort-config", &server.address);
    let args = ["--effort", "high"];
    let (mut session, mut cap) = start(&cwd, &config, &args, "auto");
    footer(&mut session, &mut cap, "high requested");
    session.write_input(b"/config\r").unwrap();
    cap.wait(&mut session, "settings search", |v| {
        v.contains("Search settings")
    });
    session.write_input(b"thinking mode").unwrap();
    cap.wait(&mut session, "filtered thinking setting", |v| {
        v.contains("Thinking mode") && !v.contains("Auto-compact")
    });
    session.write_input(b"\r \r").unwrap();
    footer(&mut session, &mut cap, "off");
    session.write_input(b"first request\r").unwrap();
    fields(&request(&server), None, false);
    cap.wait(&mut session, "off request finished", |v| {
        v.contains("CONFIG-OFF") && composer_row(v, '❯', "")
    });
    session.write_input(b"\x1bt").unwrap();
    footer(&mut session, &mut cap, "high requested");
    session.write_input(b"second request\r").unwrap();
    fields(&request(&server), Some("high"), true);
    cap.wait(&mut session, "shortcut request finished", |v| {
        v.contains("SHORTCUT-ON") && composer_row(v, '❯', "")
    });
    exit(&mut session, cap);
    let (mut session, mut cap) = start(&cwd, &config, &args, "auto");
    footer(&mut session, &mut cap, "off");
    session.write_input(b"third request\r").unwrap();
    fields(&request(&server), None, false);
    cap.wait(&mut session, "persisted switch finished", |v| {
        v.contains("RESTART-OFF") && composer_row(v, '❯', "")
    });
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after the thinking configuration changes");
}

#[test]
fn chat_cutoff_notice_survives_the_recovered_write_in_scrollback() {
    use serde_json::json;
    let page = "<!doctype html><title>Finished</title>\n";
    let write = |id: &str, arguments: &str| json!({"id":id,"type":"function","function":{"name":"Write","arguments":arguments}});
    let tool_turn = |calls: Vec<serde_json::Value>, reason: &str| {
        ScriptedReply::ok(
            json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":reason}]}),
        )
    };
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![
            tool_turn(
                vec![write(
                    "cut-id",
                    r#"{"file_path":"index.html","content":"<html"#,
                )],
                "length",
            ),
            tool_turn(
                vec![write(
                    "whole-id",
                    &json!({"file_path":"index.html","content":page}).to_string(),
                )],
                "tool_calls",
            ),
            reply("HTML-RECOVERY-DONE"),
        ],
    );
    let (cwd, config) = fixture("chat-cutoff-html", &server.address);
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &["--effort", "high", "--permission-mode", "acceptEdits"],
        "auto",
    );
    cap.wait(&mut session, "ready for HTML", |v| {
        v.contains("accept edits on") && composer_row(v, '❯', "")
    });
    session.write_input(b"write index.html\r").unwrap();
    let view = cap.wait(&mut session, "HTML completed", |v| {
        v.contains("HTML-RECOVERY-DONE") && composer_row(v, '❯', "")
    });
    let notice = "No tools from that batch ran. Retrying (1/3).";
    assert_eq!(view.matches(notice).count(), 1, "{view}");
    assert_eq!(view.matches("Write(index.html)").count(), 1, "{view}");
    assert!(
        view.find(notice).unwrap() < view.find("Write(index.html)").unwrap(),
        "{view}"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("index.html")).unwrap(),
        page
    );
    fields(&request(&server), Some("high"), true);
    let retry = request(&server);
    fields(&retry, Some("high"), true);
    assert!(
        retry["messages"]
            .to_string()
            .contains("Reissue the required calls")
    );
    assert!(!retry["messages"].to_string().contains("cut-id"));
    let follow = request(&server);
    assert!(follow["messages"].to_string().contains("whole-id"));
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after recovered HTML write");
}

fn gated_chat_request(
    listener: &TcpListener,
    session: &mut PtySession,
    cap: &mut ResizeCapture,
) -> (std::net::TcpStream, serde_json::Value) {
    listener.set_nonblocking(true).unwrap();
    let mut post = None;
    assert!(
        pump_until(session, &mut cap.bytes, Duration::from_secs(15), |_| {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    if let Some(bytes) = read_http_request(&mut socket) {
                        post = Some((socket, serde_json::from_slice(&bytes).unwrap()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("accept Chat request: {e}"),
            }
            post.is_some()
        }),
        "no Chat POST; screen:\n{}",
        screen_view_with_sizes(&cap.bytes, &cap.sizes)
    );
    post.unwrap()
}

#[test]
fn bypass_footer_shows_model_effort_and_percent_context_across_a_turn() {
    use serde_json::json;

    const MODEL_WITH_WINDOW: &str = "compat/flash-effort-fixture[128k]";
    const QUESTION: &str = "read the footer";
    const PARTIAL: &str = "Live reply";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (cwd, config) = fixture("bypass-footer-metrics", &address);
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &["--model", MODEL_WITH_WINDOW, "--effort", "high"],
        "auto",
    );
    footer(&mut session, &mut cap, "high requested");
    submit(&mut session, &mut cap, "/bypass on");
    // Typing the next prompt dismisses the local command's transient notice.
    session.write_input(QUESTION.as_bytes()).unwrap();
    let ready = cap.wait(&mut session, "bypass enabled", |view| {
        composer_row(view, '❯', QUESTION) && view.contains("bypass permissions on")
    });
    let footer_content = |view: &str| {
        let rows = view.lines().collect::<Vec<_>>();
        let editor = rows
            .iter()
            .rposition(|row| row.trim_start().starts_with('❯'))
            .unwrap();
        let mode = rows[editor + 1..]
            .iter()
            .position(|row| row.contains("bypass permissions on"))
            .unwrap();
        assert!(
            !view.contains("ctrl+o history"),
            "old session row in {view}"
        );
        assert!(
            !view.contains("esc to interrupt"),
            "old cancel hint in {view}"
        );
        let mode_row = rows[editor + mode + 1];
        assert!(
            mode_row.ends_with(&format!("  {MODEL_WITH_WINDOW} high")),
            "the complete request group must share the wide permission row:\n{view}"
        );
        assert_eq!(ratatui::text::Span::raw(mode_row).width(), 110, "{view}");
        rows[editor + mode + 1..].join(" ")
    };
    let ready_footer = footer_content(&ready);
    for field in [MODEL_WITH_WINDOW, "—% 128k"] {
        assert!(
            ready_footer.contains(field),
            "missing {field} in the permission footer:\n{ready}"
        );
    }
    assert!(effort_in_footer(&ready, "high requested"), "{ready}");
    let ready_identity = ready.lines().find(|row| row.ends_with(" high")).unwrap();
    assert!(
        ready_identity.ends_with(&format!("{MODEL_WITH_WINDOW} high")),
        "{ready}"
    );
    assert_eq!(
        ratatui::text::Span::raw(ready_identity).width(),
        110,
        "{ready}"
    );
    assert!(!ready_footer.contains("上下文"), "{ready}");
    session.write_input(b"\r").unwrap();
    let (mut socket, body) = gated_chat_request(&listener, &mut session, &mut cap);
    assert_eq!(body["stream"], true);
    assert_eq!(body["reasoning_effort"], "high");
    let delta = json!({"choices":[{"index":0,"delta":{"content":PARTIAL}}], "usage":{"prompt_tokens":64000,"completion_tokens":0}});
    let repeated = json!({"choices":[], "usage":{"prompt_tokens":64000,"completion_tokens":0}});
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\ndata: {repeated}\n\n").unwrap();
    socket.flush().unwrap();
    let live = cap.wait(&mut session, "live usage", |view| {
        view.contains(PARTIAL)
            && view.contains("50% 128k")
            && effort_in_footer(view, "high requested")
    });
    let matching_context = |text: &str, percent: u32| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|pair| pair == [format!("{percent}%").as_str(), "128k"])
    };
    let busy_footer = footer_content(&live);
    assert!(matching_context(&busy_footer, 50), "{live}");
    assert!(
        busy_footer.contains(MODEL_WITH_WINDOW) && effort_in_footer(&live, "high requested"),
        "{live}"
    );
    let finish = json!({"choices":[{"index":0,"delta":{"content":" done."},"finish_reason":"stop"}], "usage":{"prompt_tokens":64000,"completion_tokens":12800}});
    write!(socket, "data: {finish}\n\ndata: [DONE]\n\n").unwrap();
    socket.flush().unwrap();
    drop(socket);
    let idle = cap.wait(
        &mut session,
        "completed answer and updated footer",
        |view| {
            view.contains("Live reply done.")
                && matching_context(view, 60)
                && composer_row(view, '❯', "")
                && effort_in_footer(view, "high requested")
                && !view.contains('▌')
        },
    );
    let idle_footer = footer_content(&idle);
    assert!(
        matching_context(&idle_footer, 60) && idle_footer.contains(MODEL_WITH_WINDOW),
        "{idle}"
    );
    assert_eq!(idle.matches("Live reply done.").count(), 1, "{idle}");
    exit(&mut session, cap);
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_effort_not_in_messages(doc: &serde_json::Value, command: &str) {
    let messages = doc["messages"].as_array().expect("message history");
    assert!(!messages.is_empty());
    let level = command.strip_prefix("/effort ").unwrap();
    let args = format!("<command-args>{level}</command-args>");
    for message in messages {
        let text = message.to_string();
        assert!(
            !(text.contains(command)
                || (text.contains("<command-name>/effort</command-name>") && text.contains(&args))),
            "effort command leaked to message history: {message}"
        );
    }
}

fn wait_for_chat_reply(
    session: &mut PtySession,
    cap: &mut ResizeCapture,
    answer: &str,
    label: &str,
) -> String {
    let size = session.size();
    assert!(
        pump_until(session, &mut cap.bytes, Duration::from_secs(15), |bytes| {
            let view = screen_view_at(bytes, size);
            view.contains(answer)
                && !view.contains("to interrupt")
                && effort_in_footer(&view, label)
                && composer_row(&view, '❯', "")
        }),
        "waiting for {answer} with effort {label}:\n{}",
        screen_view_at(&cap.bytes, size)
    );
    screen_view_at(&cap.bytes, size)
}

fn assert_no_high_request_claim(view: &str) {
    assert!(
        !effort_in_footer(view, "high requested"),
        "false effective-effort claim in compact footer: {view}"
    );
    let text = view.to_ascii_lowercase();
    for claim in [
        "high requested",
        "high effort requested",
        "request effort: high",
    ] {
        assert!(
            !text.contains(claim),
            "false effective-effort claim: {view}"
        );
    }
}

fn busy_effort_tool_continuation(disabled: bool, env_auto: bool) {
    use serde_json::json;

    const SESSION: &str = "a80708d2-0b71-47e5-a3c5-77b258864e14";
    const ASK: &str = "Read the local effort receipt";
    const PARTIAL: &str = "FIRST-CHAT-CHUNK";
    const RECEIPT: &str = "LOCAL-READ-RECEIPT-7814";
    const FINISH: &str = "TOOL-FOLLOWUP-FINISHED";
    const RESTART: &str = "RESTART-REQUEST-FINISHED";
    let (tag, initial, setting, command, footer_before, footer_after) = if env_auto {
        (
            "busy-effort-env-auto",
            "low",
            "high",
            "/effort high",
            "auto",
            "auto",
        )
    } else if disabled {
        (
            "busy-effort-off",
            "low",
            "high",
            "/effort high",
            "off",
            "off",
        )
    } else {
        (
            "busy-effort-low",
            "high",
            "low",
            "/effort low",
            "high requested",
            "low requested",
        )
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (cwd, config) = fixture(tag, &address);
    std::fs::write(cwd.join("receipt.txt"), RECEIPT).unwrap();
    let mut args = vec![
        "--session-id",
        SESSION,
        "--tools",
        "Read",
        "--effort",
        initial,
    ];
    if disabled {
        args.extend(["--thinking", "disabled"]);
    }
    let vars: &[(&str, &str)] = if env_auto {
        &[("CLAUDE_CODE_EFFORT_LEVEL", " AuTo ")]
    } else {
        &[]
    };
    let (mut session, mut cap) = start_with_env(&cwd, &config, &args, "auto", vars);
    footer(&mut session, &mut cap, footer_before);
    session.write_input(format!("{ASK}\r").as_bytes()).unwrap();
    let (mut stream, first) = gated_chat_request(&listener, &mut session, &mut cap);
    fields(
        &first,
        (!disabled && !env_auto).then_some(initial),
        !disabled,
    );
    assert_eq!(first["stream"], true);
    assert!(first["messages"].to_string().contains(ASK));
    let server = ScriptedProvider::with_responses(listener, vec![reply(FINISH), reply(RESTART)]);

    let delta = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":PARTIAL}}]});
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").unwrap();
    stream.flush().unwrap();
    cap.wait(&mut session, "first delta on the live terminal", |v| {
        v.contains(PARTIAL)
    });
    session.write_input(command.as_bytes()).unwrap();
    cap.wait(&mut session, "command typed into the busy composer", |v| {
        v.contains(PARTIAL) && composer_row(v, '❯', command)
    });
    session.write_input(b"\r").unwrap();
    let setting_hint = format!("setting: {setting}");
    // Release even on the old queue notice so that the tool-result POST exposes the regression.
    let accepted = cap.wait(&mut session, "busy Enter consumed the command", |v| {
        v.contains(PARTIAL)
            && !composer_row(v, '❯', command)
            && composer_row(v, '❯', "")
            && (v
                .lines()
                .any(|r| r.contains("next request") && r.contains(&setting_hint))
                || v.contains("queued for next turn"))
    });
    assert_no_prompt_request(&server, "before release of the in-flight Chat response");

    let call = json!({"index":0,"id":"effort-read","type":"function","function":{
        "name":"Read", "arguments":json!({"file_path":"receipt.txt"}).to_string()
    }});
    let calls = json!({"choices":[{"index":0,"delta":{"tool_calls":[call]}}]});
    let stop = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
    write!(stream, "data: {calls}\n\ndata: {stop}\n\ndata: [DONE]\n\n").unwrap();
    stream.flush().unwrap();
    drop(stream);

    let next: serde_json::Value = serde_json::from_slice(&server.next_request(
        &mut session,
        &mut cap.bytes,
        "Read tool continuation",
    ))
    .unwrap();
    assert_effort_not_in_messages(&next, command);
    fields(
        &next,
        (!disabled && !env_auto).then_some(setting),
        !disabled,
    );
    assert!(
        accepted.lines().any(|r| r.contains("next request")
            && r.contains(footer_after)
            && r.contains(&setting_hint)),
        "misleading busy effort feedback:\n{accepted}"
    );
    if env_auto {
        assert!(
            accepted.contains("CLAUDE_CODE_EFFORT_LEVEL=auto"),
            "{accepted}"
        );
    }
    if disabled || env_auto {
        assert_no_high_request_claim(&accepted);
    }
    let messages = next["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|m| m["role"] == "assistant"
            && m["tool_calls"][0]["id"] == "effort-read"
            && m["tool_calls"][0]["function"]["name"] == "Read"),
        "{messages:?}"
    );
    assert!(
        messages.iter().any(|m| m["role"] == "tool"
            && m["tool_call_id"] == "effort-read"
            && m["content"].as_str().is_some_and(|s| s.contains(RECEIPT))),
        "{messages:?}"
    );
    let completed = wait_for_chat_reply(&mut session, &mut cap, FINISH, footer_after);
    if disabled || env_auto {
        assert_no_high_request_claim(&completed);
    }
    session.write_input(b"/effort status\r").unwrap();
    let effective = if env_auto {
        "no effort level is sent"
    } else if disabled {
        "Thinking is off for this request"
    } else {
        "Request effort: low"
    };
    let status = cap.wait(
        &mut session,
        "requested setting versus effective request",
        |v| {
            v.contains(&format!("Effort setting: {setting}"))
                && v.contains(effective)
                && effort_in_footer(v, footer_after)
                && composer_row(v, '❯', "")
        },
    );
    if disabled || env_auto {
        assert_no_high_request_claim(&status);
    }
    if env_auto {
        assert!(status.contains("CLAUDE_CODE_EFFORT_LEVEL=auto"), "{status}");
    }
    exit(&mut session, cap);
    assert_no_prompt_request(
        &server,
        "after the busy command, tool result and local status",
    );
    let saved = read_json(&config.join("data/sessions").join(format!("{SESSION}.json")));
    assert!(saved["messages"].to_string().contains(ASK));
    assert_effort_not_in_messages(&saved, command);
    let history = std::fs::read_to_string(config.join("history.jsonl")).unwrap();
    assert!(
        history.contains(ASK) && !history.contains(command),
        "{history}"
    );

    let (mut session, mut cap) = start(&cwd, &config, &[], "auto");
    let restored = format!("{setting} requested");
    footer(&mut session, &mut cap, &restored);
    session.write_input(b"check restarted setting\r").unwrap();
    let restarted = request(&server);
    fields(&restarted, Some(setting), true);
    assert!(
        restarted["messages"]
            .to_string()
            .contains("check restarted setting")
    );
    assert_effort_not_in_messages(&restarted, command);
    wait_for_chat_reply(&mut session, &mut cap, RESTART, &restored);
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after the fresh process exited");
}

#[test]
fn busy_effort_low_reaches_the_next_tool_request_and_survives_restart() {
    busy_effort_tool_continuation(false, false);
}

#[test]
fn busy_effort_high_does_not_claim_or_send_a_level_while_thinking_is_disabled() {
    busy_effort_tool_continuation(true, false);
}

#[test]
fn effort_env_auto_masks_a_busy_edit_and_the_followup_until_restart() {
    busy_effort_tool_continuation(false, true);
}

#[test]
fn effort_env_status_edits_and_headless_requests_agree_on_the_wire() {
    for (tag, raw, env, level, enabled) in [
        ("named", " mEDiuM ", Some("medium"), Some("medium"), true),
        ("integer", " +00042 ", Some("42"), Some("high"), true),
        ("integer-prefix", "42tail", Some("42"), Some("high"), true),
        ("auto", " AuTo ", Some("auto"), None, true),
        ("unset", " uNSet ", Some("auto"), None, true),
        ("off", " NoNe ", Some("none"), None, false),
        ("invalid", "bogus", None, Some("low"), true),
    ] {
        let server = ScriptedProvider::with_responses(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            vec![
                reply("HEADLESS-EFFORT-END"),
                reply("EDITED-EFFORT-END"),
                reply("CLEARED-EFFORT-END"),
            ],
        );
        let (cwd, config) = fixture(&format!("effort-env-{tag}"), &server.address);
        let vars = [("CLAUDE_CODE_EFFORT_LEVEL", raw)];
        let run = |args: &[&str]| start_with_env(&cwd, &config, args, "auto", &vars);
        let (mut headless, _) = run(&[
            "--effort",
            "low",
            "--no-session-persistence",
            "-p",
            "headless env request",
        ]);
        let (bytes, code) = headless.read_until_exit(Duration::from_secs(15)).unwrap();
        assert_eq!(code, 0, "{tag}: {}", sample(&bytes));
        assert!(String::from_utf8_lossy(&bytes).contains("HEADLESS-EFFORT-END"));
        fields(&request(&server), level, enabled);

        let (mut session, mut cap) = run(&["--effort", "low"]);
        let label = match (level, enabled) {
            (Some(level), _) => format!("{level} requested"),
            (_, true) => "auto".into(),
            (_, false) => "off".into(),
        };
        footer(&mut session, &mut cap, &label);
        submit(&mut session, &mut cap, "/effort status");
        let wire = match (level, enabled) {
            (Some(level), _) => format!("Request effort: {level}"),
            (_, true) => "no effort level is sent".into(),
            (_, false) => "Thinking is off".into(),
        };
        let status = cap.wait(
            &mut session,
            "app preference and effective wire status",
            |v| {
                v.contains("Effort setting: low (session preference)")
                    && v.contains(&wire)
                    && composer_row(v, '❯', "")
            },
        );
        if let Some(env) = env {
            assert!(
                status.contains(&format!("CLAUDE_CODE_EFFORT_LEVEL={env}")),
                "{tag}: {status}"
            );
        } else {
            assert!(
                !status.contains("CLAUDE_CODE_EFFORT_LEVEL="),
                "{tag}: {status}"
            );
        }
        submit(&mut session, &mut cap, "/effort high");
        let (notice, next_label, next_level) = if env.is_some() {
            ("Saved effort setting: high", label.as_str(), level)
        } else {
            ("Set effort level to high", "high requested", Some("high"))
        };
        let notice_view = cap.wait(
            &mut session,
            "session preference saved without overriding the environment",
            |v| v.contains(notice) && effort_in_footer(v, next_label) && composer_row(v, '❯', ""),
        );
        if let Some(env) = env {
            let notice = notice_view.split(notice).last().unwrap();
            assert!(
                notice.contains(&format!("CLAUDE_CODE_EFFORT_LEVEL={env}"))
                    && notice.contains(&wire),
                "{tag}: {notice_view}"
            );
        }
        assert_eq!(
            read_json(&config.join("settings.json"))["effortLevel"],
            "high"
        );
        submit(&mut session, &mut cap, "check after edit");
        fields(
            &live_request(&server, &mut session, &mut cap, "after the edit"),
            next_level,
            enabled,
        );
        wait_for_chat_reply(&mut session, &mut cap, "EDITED-EFFORT-END", next_label);
        submit(&mut session, &mut cap, "/effort auto");
        let (cleared, clear_label, clear_level) = if env.is_some() {
            ("Cleared the session effort setting", label.as_str(), level)
        } else {
            ("Effort level set to auto", "auto", None)
        };
        let view = cap.wait(&mut session, "clearing the app preference", |v| {
            v.contains(cleared) && effort_in_footer(v, clear_label) && composer_row(v, '❯', "")
        });
        if let Some(env) = env {
            let receipt = view.rsplit_once(cleared).unwrap().1;
            assert!(
                receipt.contains(&format!("CLAUDE_CODE_EFFORT_LEVEL={env}"))
                    && receipt.contains(&wire),
                "{tag}: {view}"
            );
        }
        assert!(
            read_json(&config.join("settings.json"))
                .get("effortLevel")
                .is_none()
        );
        submit(&mut session, &mut cap, "check after clearing the setting");
        fields(
            &live_request(&server, &mut session, &mut cap, "after clearing"),
            clear_level,
            enabled,
        );
        wait_for_chat_reply(&mut session, &mut cap, "CLEARED-EFFORT-END", clear_label);
        exit(&mut session, cap);
        assert_no_prompt_request(&server, "after isolated effort commands");
    }
}

#[test]
fn confirming_a_shared_model_stays_on_the_current_provider() {
    let other = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![reply("UNEXPECTED-ROUTE")],
    );
    let active = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![reply("ACTIVE-ROUTE")],
    );
    let (cwd, config) = fixture("shared-picker-route", &active.address);
    let path = config.join("config.json");
    let mut doc = read_json(&path);
    let providers = doc["providers"].as_array_mut().unwrap();
    let mut second_route = providers[0].clone();
    second_route["id"] = "alternate".into();
    second_route["name"] = "Alternate Chat".into();
    second_route["base_url"] = other.address.clone().into();
    providers.insert(0, second_route);
    std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let (mut session, mut cap) = start(&cwd, &config, &["--effort", "high"], "auto");
    footer(&mut session, &mut cap, "high requested");
    submit(&mut session, &mut cap, "/model");
    cap.wait(&mut session, "active route selected", |view| {
        view.lines().any(|line| {
            line.trim_start().starts_with('❯')
                && line.contains('✔')
                && line.contains("Fixture Chat")
        })
    });
    session.write_input(b"\r").unwrap();
    footer(&mut session, &mut cap, "high requested");
    submit(&mut session, &mut cap, "check the active route");
    fields(
        &live_request(&active, &mut session, &mut cap, "active gateway"),
        Some("high"),
        true,
    );
    wait_for_chat_reply(&mut session, &mut cap, "ACTIVE-ROUTE", "high requested");
    exit(&mut session, cap);
    assert_eq!(read_json(&path)["current_provider_id"], "gateway");
    assert_no_prompt_request(&other, "after accepting the active provider");
    assert_no_prompt_request(&active, "after a single turn on the active provider");
}

#[test]
fn model_confirmation_keeps_cli_effort_high_without_persisting_it() {
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![reply("MODEL-CONFIRMED"), reply("MODEL-RESTARTED")],
    );
    let (cwd, config) = fixture("effort-model-confirm", &server.address);
    let settings = config.join("settings.json");
    let original = serde_json::json!({"model": MODEL});
    std::fs::write(&settings, original.to_string()).unwrap();
    let (mut session, mut cap) = start(&cwd, &config, &["--effort", "high"], "auto");
    footer(&mut session, &mut cap, "high requested");
    session.write_input(b"/model\r").unwrap();
    cap.wait(&mut session, "current model ready for confirmation", |v| {
        v.contains("Select model") && v.contains(MODEL) && v.contains("Enter to confirm")
    });
    session.write_input(b"\r").unwrap();
    cap.wait(
        &mut session,
        "unchanged session effort after confirming the model",
        |v| {
            !v.contains("Enter to confirm")
                && composer_row(v, '❯', "")
                && effort_in_footer(v, "high requested")
        },
    );
    submit(&mut session, &mut cap, "check unedited model");
    let after = live_request(&server, &mut session, &mut cap, "unedited model");
    fields(&after, Some("high"), true);
    assert!(
        after["messages"]
            .to_string()
            .contains("check unedited model")
    );
    wait_for_chat_reply(&mut session, &mut cap, "MODEL-CONFIRMED", "high requested");
    exit(&mut session, cap);
    assert_eq!(
        read_json(&settings),
        original,
        "a model-only confirmation cannot persist CLI effort"
    );
    assert!(
        read_json(&config.join("config.json"))
            .get("effortLevel")
            .is_none()
    );

    let (mut session, mut cap) = start(&cwd, &config, &[], "auto");
    footer(&mut session, &mut cap, "auto");
    submit(&mut session, &mut cap, "check unflagged model");
    let after_restart = live_request(&server, &mut session, &mut cap, "unflagged model");
    fields(&after_restart, None, true);
    assert!(
        after_restart["messages"]
            .to_string()
            .contains("check unflagged model")
    );
    wait_for_chat_reply(&mut session, &mut cap, "MODEL-RESTARTED", "auto");
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after confirming the model and restarting");
}

#[test]
fn busy_effort_reaches_an_agent_launched_after_the_keypress() {
    use serde_json::json;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (cwd, config) = fixture(
        "busy-effort-child",
        &format!("http://{}", listener.local_addr().unwrap()),
    );
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &[
            "--effort",
            "high",
            "--tools",
            "Agent",
            "--allowed-tools",
            "Agent",
        ],
        "auto",
    );
    footer(&mut session, &mut cap, "high requested");
    session.write_input(b"delegate a title check\r").unwrap();
    let (mut socket, parent) = gated_chat_request(&listener, &mut session, &mut cap);
    fields(&parent, Some("high"), true);
    let server = ScriptedProvider::with_responses(
        listener,
        vec![reply("CHILD-RECEIPT-731"), reply("DELEGATION-FINISHED")],
    );
    let delta = json!({"choices":[{"index":0,"delta":{"content":"DELEGATION-WAIT"}}]});
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").unwrap();
    socket.flush().unwrap();
    cap.wait(&mut session, "live parent", |v| {
        v.contains("DELEGATION-WAIT")
    });
    session.write_input(b"/effort low\r").unwrap();
    cap.wait(
        &mut session,
        "new effort selected while first request is in flight",
        |v| v.contains("setting: low") && v.contains("next request"),
    );
    let args = json!({"description":"Check title", "prompt":"Return the fixture title", "subagent_type":"general-purpose"}).to_string();
    let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"delegate-731","type":"function","function":{"name":"Agent","arguments":args}}]},"finish_reason":"tool_calls"}]});
    write!(socket, "data: {call}\n\ndata: [DONE]\n\n").unwrap();
    socket.flush().unwrap();
    drop(socket);
    let child = request(&server);
    fields(&child, Some("low"), true);
    assert!(
        child["messages"]
            .to_string()
            .contains("Return the fixture title")
    );
    let follow = request(&server);
    fields(&follow, Some("low"), true);
    assert!(
        follow["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tool_call_id"] == "delegate-731"
                && m["content"].to_string().contains("CHILD-RECEIPT-731"))
    );
    wait_for_chat_reply(
        &mut session,
        &mut cap,
        "DELEGATION-FINISHED",
        "low requested",
    );
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after one delegated turn");
}

#[test]
fn effort_status_shows_the_last_response_usage_without_sending_a_query() {
    const SESSION: &str = "77bf3f37-3684-4a4e-848d-ef0f0fe43823";
    const LATEST: &str = "0 reasoning tokens out of 112 output tokens";
    const TOTAL: &str = "4550 reasoning tokens and 8159 output tokens";
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![
            ScriptedReply::ok(serde_json::json!({
                "choices": [{"message":{"tool_calls":[{"id":"write","type":"function","function":{
                    "name":"Write", "arguments":r#"{"file_path":"receipt.txt","content":"saved"}"#
                }}]}, "finish_reason":"tool_calls"}],
                "usage":{"completion_tokens":8047, "completion_tokens_details":{"reasoning_tokens":4550}}
            })),
            ScriptedReply::ok(serde_json::json!({
                "choices": [{"message": {"role": "assistant", "content": "RECEIPT-READY"}, "finish_reason": "stop"}],
                "usage": {"completion_tokens": 112, "completion_tokens_details": {"reasoning_tokens": 0}}
            })),
            ScriptedReply {
                status: "400 Bad Request",
                request_id: None,
                body: serde_json::json!({"error": {"message": "REJECTED-BEFORE-OUTPUT"}}),
            },
        ],
    );
    let (cwd, config) = fixture("effort-response-usage", &server.address);
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &[
            "--session-id",
            SESSION,
            "--effort",
            "high",
            "--tools",
            "Write",
            "--permission-mode",
            "acceptEdits",
        ],
        "auto",
    );
    cap.wait(&mut session, "initial composer", |view| {
        view.contains("accept edits on") && composer_row(view, '❯', "")
    });
    submit(&mut session, &mut cap, "Write receipt.txt and confirm");
    let body = live_request(&server, &mut session, &mut cap, "high-effort query");
    fields(&body, Some("high"), true);
    let confirm = live_request(&server, &mut session, &mut cap, "write receipt");
    assert!(
        confirm["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["tool_call_id"] == "write")
    );
    cap.wait(&mut session, "provider reply", |view| {
        view.contains("RECEIPT-READY") && composer_row(view, '❯', "")
    });
    let session_file = config.join("data/sessions").join(format!("{SESSION}.json"));
    let saved = read_json(&session_file);
    let recorded = &saved["metadata"]["last_prompt_output_usage"];
    assert_eq!(recorded["responses"], 2);
    assert_eq!(recorded["reasoning_tokens"], 4550);
    assert_eq!(recorded["output_tokens"], 8159);
    assert_eq!(
        std::fs::read_to_string(cwd.join("receipt.txt")).unwrap(),
        "saved"
    );
    // An HTTP rejection supplies no new response usage. Query status for the
    // first time after the error so a stale status screen cannot satisfy it.
    submit(&mut session, &mut cap, "Try the unavailable request");
    live_request(&server, &mut session, &mut cap, "rejected request");
    cap.wait(&mut session, "request rejected before output", |view| {
        view.contains("REJECTED-BEFORE-OUTPUT") && composer_row(view, '❯', "")
    });
    submit(&mut session, &mut cap, "/effort status");
    cap.wait(
        &mut session,
        "requested effort and reported usage",
        |view| {
            view.contains("Request effort: high")
                && view.contains(LATEST)
                && view.contains(TOTAL)
                && composer_row(view, '❯', "")
        },
    );
    exit(&mut session, cap);
    // Use the file captured before the local command so the new process has
    // no earlier status output in its transcript to satisfy the assertions.
    for older_format in [false, true] {
        let mut record = saved.clone();
        if older_format {
            record["metadata"]
                .as_object_mut()
                .unwrap()
                .remove("last_prompt_output_usage");
        }
        std::fs::write(&session_file, serde_json::to_vec(&record).unwrap()).unwrap();
        let (mut resumed, mut capture) = start(&cwd, &config, &["--resume", SESSION], "auto");
        capture.wait(&mut resumed, "resumed composer", |view| {
            composer_row(view, '❯', "")
        });
        submit(&mut resumed, &mut capture, "/effort status");
        let view = capture.wait(&mut resumed, "reported usage after resume", |view| {
            view.contains(LATEST) && composer_row(view, '❯', "")
        });
        assert_eq!(view.contains(TOTAL), !older_format, "{view}");
        exit(&mut resumed, capture);
    }
    assert_no_prompt_request(&server, "after reading the reported reasoning usage");
}

#[test]
fn chat_effort_status_reports_the_numeric_budget_sent_with_the_level() {
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![reply("NUMERIC-BUDGET-OK")],
    );
    let (cwd, config) = fixture("chat-effort-wire-budget", &server.address);
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &["--effort", "low", "--max-thinking-tokens", "2048"],
        "auto",
    );
    let label = "low requested · 2048 token budget";
    footer(&mut session, &mut cap, label);
    session.write_input(b"/effort status\r").unwrap();
    cap.wait(&mut session, "number and level shown together", |v| {
        v.contains("Request effort: low") && v.contains("2048 tokens") && composer_row(v, '❯', "")
    });
    session.write_input(b"check numeric budget\r").unwrap();
    let body = request(&server);
    assert_eq!(body["enable_thinking"], true);
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["thinking_budget"], 2048);
    assert_eq!(body["max_tokens"], 8192);
    wait_for_chat_reply(&mut session, &mut cap, "NUMERIC-BUDGET-OK", label);
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after the numeric-budget status check");
}

#[test]
fn anthropic_effort_status_matches_the_final_budget_and_operator_override() {
    use serde_json::json;
    let answer = |text| {
        ScriptedReply::ok(
            json!({"id":"msg-effort", "type":"message", "role":"assistant",
        "content":[{"type":"text", "text":text}], "stop_reason":"end_turn", "usage":{"input_tokens":1,"output_tokens":1}}),
        )
    };
    let server = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![answer("BOUND-RECEIPT"), answer("CUSTOM-RECEIPT")],
    );
    let (cwd, config) = fixture("anthropic-effort-report", &server.address);
    let path = config.join("config.json");
    let mut profile = read_json(&path);
    profile["providers"][0]["api_format"] = json!("anthropic");
    profile["providers"][0]["model"] = json!("claude-sonnet-4-6");
    std::fs::write(path, profile.to_string()).unwrap();
    for (extra, level, label, description, answer) in [
        (
            r#"{"max_tokens":2049}"#,
            "low",
            "low requested · 2048 token budget",
            "2048 tokens",
            "BOUND-RECEIPT",
        ),
        (
            r#"{"output_config":{"effort":"medium"}}"#,
            "auto",
            "custom request",
            "custom request body",
            "CUSTOM-RECEIPT",
        ),
    ] {
        let (mut session, mut cap) = start_with_env(
            &cwd,
            &config,
            &["--effort", level, "--max-thinking-tokens", "8000"],
            "auto",
            &[
                ("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1"),
                ("CLAUDE_CODE_EXTRA_BODY", extra),
            ],
        );
        footer(&mut session, &mut cap, label);
        session.write_input(b"/effort status\r").unwrap();
        cap.wait(&mut session, "wire-effective status", |v| {
            v.contains(description) && composer_row(v, '❯', "")
        });
        session.write_input(b"confirm the actual fields\r").unwrap();
        let body = request(&server);
        if level == "low" {
            assert_eq!(
                body["thinking"],
                json!({"type":"enabled", "budget_tokens":2048})
            );
            assert_eq!(body["output_config"]["effort"], "low");
            assert_eq!(body["max_tokens"], 2049);
        } else {
            assert_eq!(body["output_config"]["effort"], "medium");
        }
        wait_for_chat_reply(&mut session, &mut cap, answer, label);
        exit(&mut session, cap);
    }
    assert_no_prompt_request(&server, "after the Anthropic effort status checks");
}

#[test]
fn model_selection_fast_tier_applies_to_the_next_agent_in_the_same_session() {
    use serde_json::{Value, json};

    let cases = [(Some("Lab/Mini.v2"), "mapped-fast"), (None, "cleared-fast")];
    let mut replies = Vec::new();
    for (_, id) in cases {
        let args = json!({"description":"Check tier receipt", "prompt":format!("Report {id} receipt"), "model_tier":"fast"});
        let call = json!({"id":id, "type":"function", "function":{"name":"Agent", "arguments":args.to_string()}});
        replies.push(ScriptedReply::ok(json!({"choices":[{"index":0,"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"tool_calls"}]})));
        replies.push(reply(&format!("CHILD-OK-{id}")));
        replies.push(reply(&format!("PARENT-OK-{id}")));
    }
    let server =
        ScriptedProvider::with_responses(TcpListener::bind("127.0.0.1:0").unwrap(), replies);
    let (cwd, config) = fixture("agent-live-fast-tier", &server.address);
    let (mut session, mut cap) = start(
        &cwd,
        &config,
        &[
            "--effort",
            "high",
            "--tools",
            "Agent",
            "--allowed-tools",
            "Agent",
        ],
        "auto",
    );
    footer(&mut session, &mut cap, "high requested");
    let next = |session: &mut PtySession, cap: &mut ResizeCapture, phase: &str| -> Value {
        serde_json::from_slice(&server.next_request(session, &mut cap.bytes, phase)).unwrap()
    };
    for (mapped, id) in cases {
        let cmd = format!("/model-selection tier fast {}", mapped.unwrap_or("default"));
        submit(&mut session, &mut cap, &cmd);
        let fast = format!("Fast {}", mapped.unwrap_or("Default"));
        cap.wait(
            &mut session,
            "tier command applied without changing parent effort",
            |v| {
                v.lines()
                    .any(|r| r.contains("Updated model mappings:") && r.contains(&fast))
                    && effort_in_footer(v, "high requested")
                    && composer_row(v, '❯', "")
            },
        );
        let saved = read_json(&config.join("settings.json"));
        assert_eq!(
            saved
                .pointer("/modelSelection/fast/model")
                .and_then(Value::as_str),
            mapped
        );
        assert_no_prompt_request(&server, "after the local tier command");

        let ask = format!("Delegate the {id} check");
        session.write_input(format!("{ask}\r").as_bytes()).unwrap();
        let parent = next(&mut session, &mut cap, "initial parent request");
        fields(&parent, Some("high"), true);
        assert!(parent["messages"].to_string().contains(&ask));
        let child = next(&mut session, &mut cap, "fresh fast-tier Agent request");
        assert_eq!(child["model"], mapped.unwrap_or(MODEL));
        assert_eq!(child["enable_thinking"], true);
        assert_eq!(child["reasoning_effort"], "high");
        assert!(child["messages"].as_array().unwrap().iter().any(|m| {
            m["role"] == "user"
                && m["content"]
                    .to_string()
                    .contains(&format!("Report {id} receipt"))
        }));
        let follow = next(&mut session, &mut cap, "parent receiving the Agent result");
        fields(&follow, Some("high"), true);
        assert!(
            follow["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool"
                    && m["tool_call_id"] == id
                    && m["content"].to_string().contains(&format!("CHILD-OK-{id}")))
        );
        wait_for_chat_reply(
            &mut session,
            &mut cap,
            &format!("PARENT-OK-{id}"),
            "high requested",
        );
    }
    exit(&mut session, cap);
    assert_no_prompt_request(&server, "after both delegated turns in one session");
}
