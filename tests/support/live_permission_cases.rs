use super::*;
use serde_json::{Value, json};
use std::{fs, net::TcpStream};

// Send the terminal's BackTab encoding through ConPTY, not a fabricated KeyEvent.
const BACKTAB: &[u8] = b"\x1b[Z";
const ALLOW_BYPASS: &str = "--allow-dangerously-skip-permissions";
const ACCEPT: &str = "accept edits on";
const PLAN: &str = "plan mode on";
const BYPASS: &str = "bypass permissions on";
const DEFAULT: &str = "";
const OPENING: &str = "Waiting to send the file request.";
const DONE: &str = "Write result received.";
const DRAFT: &str = "keep this unsent draft";
const NOTE: &str = "A temporary note from the permission fixture.\n";

struct Fixture {
    root: tempfile::TempDir,
    cwd: PathBuf,
    config: PathBuf,
    address: String,
}

impl Fixture {
    fn new(address: &str) -> Self {
        // Outside the checkout: neither project settings nor ancestor instructions from
        // the developer's worktree should participate in a permission test.
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("work");
        let config = root.path().join("config");
        for dir in [&cwd, &config, &root.path().join("managed")] {
            fs::create_dir(dir).unwrap();
        }
        let canonical = cwd.canonicalize().unwrap();
        let mut projects = serde_json::Map::new();
        for path in [&cwd, &canonical] {
            let key = path
                .to_str()
                .unwrap()
                .trim_start_matches(r"\\?\")
                .replace('\\', "/");
            projects.insert(key, json!({"hasTrustDialogAccepted": true}));
        }
        fs::write(
            config.join("config.json"),
            json!({"projects": projects, "base_url": address, "model": "claude-opus-5", "api_format": "anthropic"}).to_string(),
        )
        .unwrap();
        Self {
            root,
            cwd,
            config,
            address: address.to_owned(),
        }
    }

    fn start(&self, args: &[&str]) -> Console {
        self.start_as(args, "external", DEFAULT)
    }

    fn start_as(&self, args: &[&str], user_type: &str, initial_mode: &str) -> Console {
        let address = self.address.as_str();
        let home = self.root.path().to_str().unwrap();
        let managed = self.root.path().join("managed");
        let legacy = self.config.join("legacy");
        let mut env: Vec<_> = [
            "SystemRoot",
            "WINDIR",
            "ComSpec",
            "PATH",
            "PATHEXT",
            "SystemDrive",
            "ProgramFiles",
            "ProgramFiles(x86)",
        ]
        .into_iter()
        .filter_map(|k| Some((k.to_owned(), std::env::var(k).ok()?)))
        .collect();
        // Allowlist, rather than inherit provider selectors, credentials, proxies or a
        // second HOME. The no-flag case really starts just `codeness`.
        env.extend(
            [
                ("HOME", home),
                ("USERPROFILE", home),
                ("APPDATA", home),
                ("LOCALAPPDATA", home),
                ("TEMP", home),
                ("TMP", home),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("CODENESS_CONFIG_DIR", self.config.to_str().unwrap()),
                ("CLAUDE_CONFIG_DIR", legacy.to_str().unwrap()),
                ("USER_TYPE", user_type),
                (
                    "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
                    managed.to_str().unwrap(),
                ),
                ("CODENESS_API_KEY", "sk-ant-fake-pty-permissions"),
                ("CODENESS_MODEL", "claude-opus-5"),
                ("CODENESS_API_FORMAT", "anthropic"),
                ("CODENESS_BASE_URL", address),
                ("ANTHROPIC_BASE_URL", address),
                // Only the loopback model may be reached, even if startup probes a
                // first-party service before honoring the configured provider.
                ("HTTP_PROXY", "http://127.0.0.1:0"),
                ("HTTPS_PROXY", "http://127.0.0.1:0"),
                ("ALL_PROXY", "http://127.0.0.1:0"),
                ("NO_PROXY", "127.0.0.1"),
                ("DISABLE_TELEMETRY", "1"),
                ("CODENESS_MAX_RETRIES", "0"),
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
                ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
                ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        );
        let block = pty::build_env_block(&env).expect("explicit isolated child environment");
        let exe = binary();
        let mut argv = vec![exe.to_str().unwrap()];
        argv.extend_from_slice(args);
        let size = PtySize::new(120, 34).unwrap();
        let pty = PtySession::spawn_with_env(&command_line(&argv), &self.cwd, size, Some(&block))
            .unwrap();
        let mut ui = Console {
            pty,
            cap: ResizeCapture::new(size),
        };
        ui.wait("initial permission mode", |view| {
            mode_frame(view, '❯', "", initial_mode, false)
        });
        ui
    }
}

struct Console {
    pty: PtySession,
    cap: ResizeCapture,
}

// Only consider the footer BELOW the current composer, never a historical mode
// announcement, echoed slash command or approval choice in scrollback.
fn mode_frame(view: &str, marker: char, draft: &str, mode: &str, busy: bool) -> bool {
    let rows: Vec<_> = view.lines().collect();
    let Some(at) = rows
        .iter()
        .rposition(|line| line.trim_start().starts_with(['❯', '>']))
    else {
        return false;
    };
    if !composer_row(rows[at], marker, draft) {
        return false;
    }
    let footer = &rows[at + 1..];
    if mode == DEFAULT {
        let ready = if busy {
            footer.iter().any(|row| compact_fixture_usage_footer(row))
        } else {
            let hint = if draft.is_empty() {
                PROMPT_FOOTER
            } else {
                "F1 for shortcuts"
            };
            footer.iter().any(|row| row.contains(hint))
        };
        ready && !footer.iter().any(|row| row.contains("to cycle"))
    } else {
        footer
            .iter()
            .any(|row| row.contains(mode) && row.contains("to cycle"))
    }
}

impl Console {
    fn keys(&mut self, bytes: &[u8]) {
        self.pty.write_input(bytes).unwrap();
    }

    fn wait(&mut self, phase: &str, ready: impl Fn(&str) -> bool) -> String {
        self.cap.wait(&mut self.pty, phase, ready)
    }

    fn expect_mode(&mut self, marker: char, draft: &str, mode: &str) {
        self.wait(
            &format!("{marker} {draft:?}, effective footer {mode:?}"),
            |v| mode_frame(v, marker, draft, mode, true),
        );
    }

    fn cycle(&mut self, marker: char, draft: &str, mode: &str) {
        self.keys(BACKTAB);
        self.expect_mode(marker, draft, mode);
    }

    fn command(&mut self, line: &str) {
        self.keys(line.as_bytes());
        self.wait(line, |v| composer_row(v, '❯', line));
        self.keys(b"\r");
    }

    fn bypass(&mut self, on: bool) {
        self.command(if on { "/bypass on" } else { "/bypass off" });
        self.wait("command returned the editor", |v| composer_row(v, '❯', ""));
        // Editing dismisses any transient local-command notice. Assert the actual
        // indicator, not the presence of the word 'bypass' in that notice.
        let mode = if on { BYPASS } else { DEFAULT };
        self.keys(b"probe");
        self.expect_mode('❯', "probe", mode);
        self.keys(b"\x15");
        self.expect_mode('❯', "", mode);
    }

    fn exit(mut self) {
        let (out, code) = quit_with_exit_command(&mut self.pty, self.cap.bytes);
        assert_eq!(code, 0, "{}", sample(&out));
    }
}

fn sse(socket: &mut TcpStream, events: &[Value]) {
    for event in events {
        write!(
            socket,
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        )
        .unwrap();
    }
    socket.flush().unwrap();
}

fn has_write(body: &Value) -> bool {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["name"] == "Write")
}

fn next_model_post(ui: &mut Console, listener: &TcpListener) -> (TcpStream, Vec<u8>) {
    listener.set_nonblocking(true).unwrap();
    let mut post = None;
    let received = pump_until(
        &mut ui.pty,
        &mut ui.cap.bytes,
        Duration::from_secs(30),
        |_| {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    if let Some(body) = read_http_request(&mut socket) {
                        post = Some((socket, body));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("accepting the Messages request: {e}"),
            }
            post.is_some()
        },
    );
    assert!(
        received,
        "no model POST:\n{}",
        screen_view_at(&ui.cap.bytes, ui.pty.size())
    );
    post.unwrap()
}

// Until release_write is called, the child has real streamed text but no tool
// arguments or stop reason to dispatch.
fn opening_socket(ui: &mut Console, listener: &TcpListener, prompt: &str) -> TcpStream {
    ui.command(prompt);
    let (mut socket, body) = next_model_post(ui, listener);
    assert_wire_user_turns(&body, &[prompt]);
    let request: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(request["stream"], true);
    assert!(has_write(&request));
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    sse(
        &mut socket,
        &[
            json!({"type":"message_start","message":{"id":"msg_permission","role":"assistant","type":"message","model":"scripted","content":[],"stop_reason":null,"usage":{"input_tokens":7,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":OPENING}}),
        ],
    );
    ui.wait("first SSE text before tool_use", |v| v.contains(OPENING));
    socket
}

fn release_write(mut socket: TcpStream, id: &str, file: &str) {
    let args = json!({"file_path":file,"content":NOTE}).to_string();
    sse(
        &mut socket,
        &[
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":id,"name":"Write","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":args}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":12}}),
            json!({"type":"message_stop"}),
        ],
    );
}

fn post(provider: &ScriptedProvider) -> Value {
    let bytes = provider
        .requests
        .recv_timeout(Duration::from_secs(3))
        .expect("captured Messages POST");
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn cancelling_the_confirmation_keeps_the_completed_write_in_memory() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&format!("http://{}", listener.local_addr().unwrap()));
    let mut ui = fixture.start(&[
        "--base-url",
        &fixture.address,
        "--settings",
        r#"{"cleanupPeriodDays":0}"#,
        "--allowed-tools",
        "Write",
    ]);
    let opening = opening_socket(&mut ui, &listener, "Write a note once");
    release_write(opening, "write-before-cancel", "note.txt");
    let (confirm, posted) = next_model_post(&mut ui, &listener);
    let posted: Value = serde_json::from_slice(&posted).unwrap();
    assert!(
        posted["messages"]
            .to_string()
            .contains("write-before-cancel")
    );
    let note = fixture.cwd.join("note.txt");
    assert_eq!(fs::read_to_string(&note).unwrap(), NOTE);

    ui.keys(b"\x03");
    ui.wait("cancel after the completed Write", |view| {
        view.contains("Request cancelled by user") && composer_row(view, '❯', "")
    });
    drop(confirm);
    fs::write(&note, "after cancel").unwrap();
    let next = ScriptedProvider::on_listener(listener, vec![assistant_text(DONE)]);
    ui.command("What happened on the previous turn?");
    let replay: Value = serde_json::from_slice(&next.next_request(
        &mut ui.pty,
        &mut ui.cap.bytes,
        "user follow-up after cancelling the confirmation",
    ))
    .unwrap();
    let blocks: Vec<_> = replay["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["content"].as_array())
        .flatten()
        .collect();
    assert_eq!(
        blocks
            .iter()
            .filter(|b| b["type"] == "tool_use" && b["id"] == "write-before-cancel")
            .count(),
        1
    );
    assert_eq!(
        blocks
            .iter()
            .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == "write-before-cancel")
            .count(),
        1
    );
    assert!(
        replay["messages"]
            .to_string()
            .contains("[Request interrupted by user]")
    );
    assert_eq!(fs::read_to_string(note).unwrap(), "after cancel");
    ui.wait("returned to idle after the follow-up", |view| {
        view.contains(DONE) && composer_row(view, '❯', "")
    });
    ui.exit();
    assert_no_prompt_request(&next, "after a single explicit follow-up");
}

fn assert_receipt(provider: &ScriptedProvider, id: &str, error: bool, message: &str) {
    let body = post(provider);
    let messages = body["messages"].as_array().unwrap();
    assert!(
        !body["messages"].to_string().contains(DRAFT),
        "draft left the editor"
    );
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    let results: Vec<_> = last["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["type"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 1, "last message: {last}");
    let result = results[0];
    assert_eq!(result["tool_use_id"], id, "{result}");
    assert_eq!(
        result["is_error"].as_bool().unwrap_or(false),
        error,
        "{result}"
    );
    assert!(
        result["content"].to_string().contains(message),
        "wrong tool result: {result}"
    );
}

fn live_write(file: &str, modes: &[&str], allowed: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&format!("http://{}", listener.local_addr().unwrap()));
    let mut ui = fixture.start(&[ALLOW_BYPASS]);
    let socket = opening_socket(&mut ui, &listener, "Prepare a temporary note.");
    let follow = ScriptedProvider::on_listener(listener, vec![assistant_text(DONE)]);
    ui.keys(DRAFT.as_bytes());
    ui.expect_mode('❯', DRAFT, DEFAULT);
    for mode in modes {
        ui.cycle('❯', DRAFT, mode);
    }
    let path = fixture.cwd.join(file);
    assert!(!path.try_exists().unwrap());
    assert_no_prompt_request(&follow, "before releasing the Write block");
    release_write(socket, "live-write", file);
    let mode = *modes.last().unwrap();
    ui.wait(
        "tool loop finished with the same draft and permission footer",
        |v| v.contains(DONE) && mode_frame(v, '❯', DRAFT, mode, true),
    );
    if allowed {
        assert_receipt(
            &follow,
            "live-write",
            false,
            "File created successfully at:",
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), NOTE);
    } else {
        assert_receipt(
            &follow,
            "live-write",
            true,
            "Permission to use Write has been denied",
        );
        assert!(!path.try_exists().unwrap(), "plan wrote {}", path.display());
    }
    // The next idle cycle must continue from the live mode, not from startup.
    let next = if allowed { DEFAULT } else { BYPASS };
    ui.cycle('❯', DRAFT, next);
    ui.keys(b"\x15");
    ui.expect_mode('❯', "", next);
    ui.exit();
    assert_no_prompt_request(&follow, "after discarding the unsubmitted draft");
}

#[test]
fn streaming_backtab_selects_plan_before_write_and_keeps_the_draft() {
    live_write("plan-note.txt", &[ACCEPT, PLAN], false);
}

#[test]
fn streaming_backtab_cycles_through_default_then_bypasses_the_pending_write() {
    live_write(
        "bypass-note.txt",
        &[ACCEPT, PLAN, BYPASS, DEFAULT, ACCEPT, PLAN, BYPASS],
        true,
    );
}

fn write_reply(id: &str, file: &str) -> Value {
    tool_use(id, "Write", json!({"file_path":file,"content":NOTE}))
}

fn reject_write(
    ui: &mut Console,
    fixture: &Fixture,
    provider: &ScriptedProvider,
    id: &str,
    file: &str,
    done: &str,
) {
    ui.wait("Write is waiting for explicit approval", |v| {
        v.contains(file) && v.contains("1. Yes") && v.contains("3. No")
    });
    assert!(has_write(&post(provider)));
    let path = fixture.cwd.join(file);
    assert!(!path.try_exists().unwrap());
    ui.keys(BACKTAB);
    // Request a fresh dialog frame; BackTab may move focus but cannot decide.
    ui.keys(b"\x1b[B");
    ui.wait("approval still owns the keyboard after BackTab", |v| {
        v.contains(file) && v.contains("1. Yes") && v.contains("3. No")
    });
    assert_no_prompt_request(provider, "before explicitly rejecting");
    assert!(!path.try_exists().unwrap());
    ui.keys(b"\x1b");
    ui.wait("explicit rejection returned to the default editor", |v| {
        v.contains(done) && mode_frame(v, '❯', "", DEFAULT, false)
    });
    assert_receipt(provider, id, true, "tool use was rejected");
    assert!(
        !path.try_exists().unwrap(),
        "approval BackTab granted Write"
    );
}

#[test]
fn approval_backtab_does_not_approve_a_write() {
    let provider =
        ScriptedProvider::start(vec![write_reply("ask", "ask.txt"), assistant_text(DONE)]);
    let fixture = Fixture::new(&provider.address);
    let mut ui = fixture.start(&[ALLOW_BYPASS]);
    ui.command("Try the approval dialog.");
    reject_write(&mut ui, &fixture, &provider, "ask", "ask.txt", DONE);
    ui.exit();
    assert_no_prompt_request(&provider, "after rejecting the write");
}

#[test]
fn bare_bypass_on_authorizes_one_session_and_off_restores_approval() {
    let provider = ScriptedProvider::start(vec![
        write_reply("on", "authorized.txt"),
        assistant_text("Authorized note finished."),
        write_reply("off", "unauthorized.txt"),
        assistant_text(DONE),
    ]);
    let fixture = Fixture::new(&provider.address);
    let mut ui = fixture.start(&[]);
    ui.bypass(true);
    ui.command("Make the authorized note.");
    ui.wait("explicitly authorized write completed", |v| {
        v.contains("Authorized note finished.") && mode_frame(v, '❯', "", BYPASS, false)
    });
    assert!(has_write(&post(&provider)));
    assert_receipt(&provider, "on", false, "File created successfully at:");
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("authorized.txt")).unwrap(),
        NOTE
    );
    ui.bypass(false);
    ui.command("Try another note after opting out.");
    reject_write(
        &mut ui,
        &fixture,
        &provider,
        "off",
        "unauthorized.txt",
        DONE,
    );
    ui.bypass(true);
    ui.exit();
    let mut ui = fixture.start(&[]);
    // A new process starts in default. Cycling is a fresh explicit keyboard
    // choice and may enter bypass locally without the startup-only flag.
    for mode in [ACCEPT, PLAN, BYPASS, DEFAULT] {
        ui.cycle('❯', "", mode);
    }
    ui.exit();
    assert_no_prompt_request(&provider, "after restart without a bypass opt-in");
}

#[test]
fn managed_disable_rejects_bypass_on_and_removes_bypass_from_the_cycle() {
    let provider = ScriptedProvider::start(vec![
        write_reply("managed", "managed.txt"),
        assistant_text(DONE),
    ]);
    let fixture = Fixture::new(&provider.address);
    fs::write(
        fixture.root.path().join("managed/managed-settings.json"),
        json!({"permissions":{"disableBypassPermissionsMode":"disable"}}).to_string(),
    )
    .unwrap();
    // Only ant understands the private managed-settings directory override. Its
    // default-mode cycle differs, so start in plan: even with the opt-in flag,
    // the next hop must skip bypass when this policy is active.
    let mut ui = fixture.start_as(&["--permission-mode", "plan", ALLOW_BYPASS], "ant", PLAN);
    ui.cycle('❯', "", DEFAULT);
    // The startup banner already mentions the policy. Only a refusal following
    // the submitted command, above the now-empty editor, is its answer.
    ui.command("/bypass on");
    ui.wait("command-specific policy refusal", |v| {
        let mut response = v
            .lines()
            .skip_while(|line| !composer_row(line, '❯', "/bypass on"))
            .skip(1);
        let mut text = String::new();
        for row in response.by_ref() {
            if composer_row(row, '❯', "") {
                let text = text.to_ascii_lowercase();
                return text.contains("bypass")
                    && !text.contains("unknown")
                    && ["disabled", "policy", "prohibit", "not allowed"]
                        .iter()
                        .any(|s| text.contains(s));
            }
            text.push_str(row);
            text.push(' ');
        }
        false
    });
    ui.command("Try the policy-protected write.");
    reject_write(&mut ui, &fixture, &provider, "managed", "managed.txt", DONE);
    ui.exit();
    assert_no_prompt_request(&provider, "after the policy rejection");
}

fn outdent(ui: &mut Console, marker: char, first: &str, second: &str) {
    ui.keys(F6);
    ui.wait("F6 multiline editor", |v| v.contains(MULTILINE_HINT));
    ui.keys(format!("{first}\r    {second}").as_bytes());
    let column = |v: &str| {
        v.lines().zip(v.lines().skip(1)).find_map(|(a, b)| {
            (composer_row(a, marker, first) && b.trim() == second)
                .then(|| b.chars().take_while(|c| c.is_whitespace()).count())
        })
    };
    let indented = ui.wait("two lines including the indent", |v| {
        column(v).is_some_and(|c| c >= 4)
    });
    let want = column(&indented).unwrap() - 4;
    ui.keys(BACKTAB);
    ui.wait("BackTab removed four spaces without leaving F6", |v| {
        v.contains(MULTILINE_HINT) && column(v) == Some(want)
    });
    ui.keys(F6);
    ui.wait(
        "outdented draft in ordinary mode with unchanged permission footer",
        |v| !v.contains(MULTILINE_HINT) && mode_frame(v, marker, first, DEFAULT, true),
    );
}

#[test]
fn f6_backtab_outdents_without_cycling_permissions_in_idle_and_busy_editors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let first = DelayedSseProvider::on_listener(
        listener.try_clone().unwrap(),
        "Open for editing.",
        " Closed.",
    );
    let fixture = Fixture::new(&first.address);
    let mut ui = fixture.start(&[ALLOW_BYPASS]);
    outdent(&mut ui, '❯', "first", "note");
    ui.keys(b"\r");
    ui.wait("held first reply", |v| v.contains("Open for editing."));
    assert_wire_user_turns(&first.requests.try_recv().unwrap(), &["first\nnote"]);
    let follow =
        ScriptedProvider::on_listener(listener, vec![assistant_text("Folded draft received.")]);
    outdent(&mut ui, '❯', "second", "note");
    first.release_final();
    ui.wait("outdented busy draft folded back to idle", |v| {
        v.contains("Open for editing. Closed.") && mode_frame(v, '❯', "second", DEFAULT, false)
    });
    assert_no_prompt_request(&follow, "before explicit submission of multiline draft");
    ui.keys(b"\r");
    ui.wait("follow-up answered", |v| {
        v.contains("Folded draft received.") && mode_frame(v, '❯', "", DEFAULT, false)
    });
    let body = follow.requests.try_recv().unwrap();
    assert_wire_user_turns(&body, &["first\nnote", "second\nnote"]);
    first.assert_server_ok();
    ui.exit();
    assert_no_prompt_request(&follow, "after explicit multiline submission");
}
