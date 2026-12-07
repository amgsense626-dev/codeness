use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Command,
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};

fn fixture(replies: Vec<String>) -> (String, mpsc::Receiver<Vec<Value>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            let (mut socket, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            let mut data = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0, "request ended before headers");
                data.extend_from_slice(&chunk[..count]);
                if let Some(index) = data.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            while data.len() < header_end + length {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0, "request body truncated");
                data.extend_from_slice(&chunk[..count]);
            }
            requests.push(serde_json::from_slice(&data[header_end..header_end + length]).unwrap());
            let content_type = if reply.starts_with("data:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            socket.flush().unwrap();
        }
        sender.send(requests).unwrap();
    });
    (address, receiver, handle)
}

fn cli_command(dir: &std::path::Path, url: &str, args: &[&str]) -> Command {
    let mut command = auth_command(dir);
    command
        .env("CODENESS_API_KEY", "fixture-key")
        // The apiverify lane made legacy's streaming→non-streaming fallback
        // default-on. These process fixtures use one-reply mocks, so a failed
        // stream would be re-issued into a server with no second answer and
        // wait for the default timeout. Opt out through legacy's own switch;
        // the fallback path has dedicated loopback tests in
        // `tests/e2e_r130_api_protocol.rs`.
        .env("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1")
        .args([
            "--api-format",
            "openai",
            "--base-url",
            url,
            "--model",
            "fixture",
        ])
        .args(args);
    command
}

fn cli(dir: &std::path::Path, url: &str, args: &[&str]) -> std::process::Output {
    cli_command(dir, url, args).output().unwrap()
}

#[test]
fn export_command_renders_current_directory_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("exportable.json"),
        serde_json::json!({
            "version": 2,
            "id": "exportable",
            "name": null,
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "user", "content": "hello export"},
                {"role": "assistant", "content": "exported answer"}
            ],
            "rich_history": [
                {
                    "role": "user",
                    "content": [{"Text": "hello export"}]
                },
                {
                    "role": "assistant",
                    "content": [{"Text": "exported answer"}]
                }
            ],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args(["export", "--session", "exportable", "--stdout"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("User:\nhello export"));
    assert!(
        stdout.contains("Assistant:\nexported answer"),
        "stdout={stdout:?}"
    );
}

/// `mcp --help` must reach the ported verb table, not clap's generic usage.
///
/// The in-process grammar tests in `rust/mcp.rs` cannot see this: they call
/// `parse_mcp_args` directly, so they pass whether or not clap intercepts
/// `--help` first. This is the one assertion that guards the
/// `disable_help_flag = true` attribute on `Command::Mcp` — remove that
/// attribute and this test fails with clap's
/// `Usage: codeness[.exe] mcp [ARGS]...`, which is the shape it replaced.
/// Red-proven, not assumed.
///
/// Config is pinned to a scratch dir because a sibling test this session wrote
/// to the real `~/.codeness/config.json` by resolving config from the ambient
/// home, and nothing here should touch it either way.
#[test]
fn mcp_help_flag_reaches_the_ported_verb_table() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let flag = run(&["mcp", "--help"]);
    let short = run(&["mcp", "-h"]);
    let word = run(&["mcp", "help"]);
    assert!(
        flag.contains("Usage: codeness mcp [options] [command]"),
        "the commander-shaped header must survive: {flag:?}"
    );
    assert!(
        !flag.contains("[ARGS]"),
        "clap intercepted --help and printed its generic usage: {flag:?}"
    );
    assert_eq!(flag, short, "--help and -h must agree");
    assert_eq!(flag, word, "--help and the help verb must agree");
}

/// `--chrome` / `--no-chrome` must reach the startup hook instead of the old
/// `validation.rs` refusal, and the long help must carry legacy's exact option
/// copy (`src/main.tsx:1012`). This is the black-box half: the unit tests drive
/// `chrome::chrome_startup_wiring`, they cannot prove the option survived clap.
#[test]
fn chrome_flags_parse_and_long_help_names_the_integration() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| auth_run(dir.path(), args);
    let help = run(&["--help"]);
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--chrome"), "{stdout}");
    assert!(
        stdout.contains("Enable Claude in Chrome integration"),
        "legacy's option copy is missing: {stdout}"
    );
    assert!(stdout.contains("--no-chrome"), "{stdout}");
    // These are independent boolean options, not a clap conflict. Pin the
    // help spelling too, but prove parser acceptance without help below.
    for args in [
        ["--chrome", "--no-chrome", "--help"],
        ["--no-chrome", "--chrome", "--help"],
    ] {
        let combined = run(&args);
        assert_eq!(
            combined.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&combined.stderr)
        );
        assert_eq!(combined.stdout, help.stdout, "{args:?}");
        assert!(combined.stderr.is_empty(), "{args:?}");
    }
    assert!(
        !dir.path().join("config/data/sessions").exists(),
        "help must not start a session"
    );
    // Help can short-circuit clap validation. With credentials scrubbed, both
    // non-help orders must instead reach the credential gate, never a provider.
    // --no-chrome also prevents integration startup for either order.
    for flags in [["--chrome", "--no-chrome"], ["--no-chrome", "--chrome"]] {
        let output = run(&[
            flags[0],
            flags[1],
            "--api-format",
            "openai",
            "--base-url",
            "http://127.0.0.1:9",
            "-p",
            "hello",
        ]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{flags:?}: {stderr}");
        assert!(
            stderr.contains("set CODENESS_API_KEY"),
            "{flags:?}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{flags:?}");
    }
}

#[test]
fn session_messages_command_filters_system_and_paginates() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("messages.json"),
        serde_json::json!({
            "version": 2,
            "id": "messages",
            "name": null,
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "system", "content": "internal"},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer"},
                {"role": "user", "content": "second"}
            ],
            "rich_history": [],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args([
            "session", "messages", "messages", "--limit", "1", "--offset", "1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let values: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(values[0]["role"], "assistant");
    assert_eq!(values[0]["content"], "answer");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("internal"));

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args([
            "session",
            "messages",
            "messages",
            "--include-system",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let values: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(values[0]["role"], "system");
    assert_eq!(values[0]["content"], "internal");
}

#[test]
fn headless_branch_rejects_interactive_command_without_fork_or_provider_request() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("branch-source.json"),
        serde_json::json!({
            "version": 2,
            "id": "branch-source",
            "name": "Source",
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer"}
            ],
            "rich_history": [
                {"role": "user", "content": [{"Text": "first"}]},
                {"role": "assistant", "content": [{"Text": "answer"}]}
            ],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    // `-p` uses the reduced headless slash catalog: /branch is interactive
    // only. Rejection is the unknown-skill result with rc 0, not a CLI error.
    // This process fixture cannot drive a real TUI. Interactive dispatch stays
    // covered in rust/slash.rs, and stored fork naming, lineage and transcript
    // preservation in session::tests::locator_fork_for_branch_numbers_against_stored_titles_and_saves.
    let source_before = std::fs::read(sessions.join("branch-source.json")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut child = cli_command(
        dir.path(),
        &url,
        &["-p", "--resume", "branch-source", "/branch feature work"],
    )
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    // An accidental provider call would wait on this deliberately silent
    // listener for the 600-second transport timeout. Bound the entire child
    // instead, killing and reaping it before reporting the regression.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "/branch did not exit within 15s: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Unknown skill: branch\n");
    assert!(output.stderr.is_empty());
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "rejecting an interactive-only command must not contact the provider"
    );
    // Session discovery may build its metadata index while resuming. That is
    // not a new conversation; allow only that known sidecar, no fork or other
    // unexpected files (session.rs::SESSION_INDEX_FILE_NAME).
    let files = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != ".sessions-index.json")
        .collect::<Vec<_>>();
    assert_eq!(files, vec![std::ffi::OsString::from("branch-source.json")]);
    let source_after: Value =
        serde_json::from_slice(&std::fs::read(sessions.join("branch-source.json")).unwrap())
            .unwrap();
    let source_before: Value = serde_json::from_slice(&source_before).unwrap();
    // Resume persists startup metadata such as the plan slug before slash
    // dispatch (main.rs). The conversation and lineage must remain untouched.
    for field in [
        "id",
        "name",
        "parent_id",
        "forked_from",
        "messages",
        "rich_history",
        "checkpoints",
    ] {
        assert_eq!(source_after[field], source_before[field], "changed {field}");
    }
}

#[test]
fn session_rename_updates_rust_native_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("renameable.json"),
        serde_json::json!({
            "version": 2,
            "id": "renameable",
            "name": null,
            "created_at": 1,
            "updated_at": 2,
            "messages": [],
            "rich_history": [],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args(["session", "rename", "renameable", "Login cleanup"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sessions.join("renameable.json")).unwrap())
            .unwrap();
    assert_eq!(saved["name"], "Login cleanup");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Session renamed"));
}

#[test]
fn session_list_exposes_metadata_without_transcript_contents() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("listed.json"),
        serde_json::json!({
            "version": 2,
            "id": "listed",
            "name": "A listed session",
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "user", "content": "private prompt"},
                {"role": "assistant", "content": "private answer"}
            ],
            "rich_history": [],
            "parent_id": null,
            "forked_from": null,
            "metadata": {
                "cwd": dir.path().to_string_lossy(),
                "tag": "work",
                "worktree": "topic"
            },
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args(["session", "list"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value[0]["id"], "listed");
    assert_eq!(value[0]["message_count"], 2);
    assert_eq!(value[0]["tag"], "work");
    assert_eq!(value[0]["worktree"], "topic");
    assert!(value[0].get("messages").is_none());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private prompt"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("private answer"));
}

#[test]
fn session_list_filters_by_directory_and_paginates_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for (id, cwd, updated_at) in [
        ("current", dir.path().to_string_lossy().into_owned(), 3_u64),
        (
            "other",
            dir.path().join("other").to_string_lossy().into_owned(),
            2_u64,
        ),
    ] {
        std::fs::write(
            sessions.join(format!("{id}.json")),
            serde_json::json!({
                "version": 2,
                "id": id,
                "name": null,
                "created_at": 1,
                "updated_at": updated_at,
                "messages": [],
                "rich_history": [],
                "parent_id": null,
                "forked_from": null,
                "metadata": {"cwd": cwd},
                "checkpoints": []
            })
            .to_string(),
        )
        .unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args([
            "session",
            "list",
            "--dir",
            dir.path().to_str().unwrap(),
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 1);
    assert_eq!(value[0]["id"], "current");
}

#[test]
fn session_tag_and_rewind_update_rust_native_history() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("history.json"),
        serde_json::json!({
            "version": 2,
            "id": "history",
            "name": null,
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer"},
                {"role": "user", "content": "second"}
            ],
            "rich_history": [
                {"role": "user", "content": [{"Text": "first"}]},
                {"role": "assistant", "content": [{"Text": "answer"}]},
                {"role": "user", "content": [{"Text": "second"}]}
            ],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();

    for args in [
        ["session", "tag", "history", "work"],
        ["session", "tag", "history", "work"],
        ["session", "rewind", "history", "2"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", &config)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(sessions.join("history.json")).unwrap())
            .unwrap();
    assert!(saved["metadata"]["tag"].is_null());
    assert_eq!(saved["messages"].as_array().unwrap().len(), 2);
    assert_eq!(saved["checkpoints"].as_array().unwrap().len(), 1);
}

#[test]
fn provider_command_manages_non_secret_rust_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({
            "current_provider_id": "one",
            "providers": [{
                "id": "one",
                "name": "Primary",
                "api_format": "anthropic",
                "model": "model-a",
                "api_key_env": "CODENESS_TEST_KEY"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", &config)
            .args(args)
            .output()
            .unwrap()
    };
    let list = run(&["provider"]);
    assert!(list.status.success());
    assert!(String::from_utf8_lossy(&list.stdout).contains("Primary"));
    assert!(
        run(&["provider", "add", "Backup", "openai"])
            .status
            .success()
    );
    assert!(
        run(&["provider", "rename", "2", "Backup Renamed"])
            .status
            .success()
    );
    assert!(
        run(&[
            "provider",
            "set",
            "2",
            "--format",
            "openai-responses",
            "--base-url",
            "http://localhost:1234/v1",
            "--model",
            "gpt-5",
            "--max-tokens",
            "2048",
            "--api-key-env",
            "BACKUP_API_KEY",
        ])
        .status
        .success()
    );
    let secret = run(&["provider", "set", "2", "--api-key", "do-not-store"]);
    assert!(!secret.status.success());
    assert!(
        String::from_utf8_lossy(&secret.stderr).contains("never stored"),
        "{}",
        String::from_utf8_lossy(&secret.stderr)
    );
    let insecure = run(&[
        "provider",
        "set",
        "2",
        "--base-url",
        "http://example.test/v1",
    ]);
    assert!(!insecure.status.success());
    assert!(String::from_utf8_lossy(&insecure.stderr).contains("must use HTTPS"));
    assert!(run(&["add-model", "2", "gpt-5"]).status.success());
    assert!(run(&["remove-model", "2", "gpt-5"]).status.success());
    assert!(run(&["provider", "use", "2"]).status.success());
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config.join("config.json")).unwrap())
            .unwrap();
    assert_eq!(
        saved["current_provider_id"].as_str().unwrap(),
        saved["providers"][1]["id"].as_str().unwrap()
    );
    assert_eq!(saved["providers"][1]["name"], "Backup Renamed");
    assert_eq!(saved["providers"][1]["api_format"], "openai_responses");
    assert_eq!(
        saved["providers"][1]["base_url"],
        "http://localhost:1234/v1"
    );
    // `add-model` makes the added id current, so `remove-model` of that same
    // id clears the provider model (no remaining saved models): legacy
    // `remove-model.ts:46-47` promotes `remainingModels[0] ?? undefined`.
    assert_eq!(saved["providers"][1]["model"], serde_json::Value::Null);
    assert_eq!(saved["providers"][1]["saved_models"], serde_json::json!([]));
    assert_eq!(saved["providers"][1]["max_tokens"], 2048);
    assert_eq!(saved["providers"][1]["api_key_env"], "BACKUP_API_KEY");
    assert!(saved["providers"][0].get("api_key").is_none());
}

#[test]
fn status_command_reports_rust_session_without_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("status.json"),
        serde_json::json!({
            "version": 2,
            "id": "status",
            "name": "Status session",
            "created_at": 1,
            "updated_at": 2,
            "messages": [{"role": "user", "content": "hello"}],
            "rich_history": [],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy(), "tag": "work"},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args(["status"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("session: status"));
    assert!(stdout.contains("title: Status session"));
    assert!(stdout.contains("tag: work"));
    assert!(!stdout.contains("api_key"));
}

#[test]
fn permissions_command_reports_safe_policy_summary() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["permissions"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("read: allow"));
    assert!(stdout.contains("write: ask"));
    assert!(!stdout.contains("api_key"));
}

#[test]
fn context_command_reports_structural_session_usage() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let sessions = config.join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(
        sessions.join("context.json"),
        serde_json::json!({
            "version": 2,
            "id": "context",
            "name": null,
            "created_at": 1,
            "updated_at": 2,
            "messages": [
                {"role": "user", "content": "hello"}
            ],
            "rich_history": [
                {"role": "user", "content": [{"Text": "hello"}]}
            ],
            "parent_id": null,
            "forked_from": null,
            "metadata": {"cwd": dir.path().to_string_lossy()},
            "checkpoints": []
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", &config)
        .args(["context"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("messages: 1"));
    assert!(stdout.contains("rich blocks: 1"));
}

#[test]
fn public_tool_loop_sends_result_and_next_request() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sample.txt"), "fixture content").unwrap();
    let (url, requests, handle) = fixture(vec![
        json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"call-1","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"sample.txt\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
        json!({"choices":[{"message":{"content":"read completed"},"finish_reason":"stop"}]}).to_string(),
    ]);
    let result = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--tools",
            "Read",
            "--",
            "inspect",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("read completed"),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0]["tools"][0]["function"]["name"], "Read");
    assert_eq!(
        received[1]["messages"].as_array().unwrap().last().unwrap()["tool_call_id"],
        "call-1"
    );
    assert!(
        received[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("fixture content")
    );
}

#[test]
fn tool_history_persists_and_resumes_without_disabling_sessions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sample.txt"), "persistent content").unwrap();
    let (url, requests, handle) = fixture(vec![
        json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"persist-call","type":"function","function":{"name":"Read","arguments":"{\"file_path\":\"sample.txt\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
        json!({"choices":[{"message":{"content":"first complete"},"finish_reason":"stop"}]}).to_string(),
        json!({"choices":[{"message":{"content":"resumed complete"},"finish_reason":"stop"}]}).to_string(),
    ]);
    let first = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--session-id",
            "44444444-4444-4444-8444-444444444444",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
            "--",
            "first",
        ],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--resume",
            "44444444-4444-4444-8444-444444444444",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
            "--",
            "second",
        ],
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let captured = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert!(captured.len() >= 3);
    let resumed_messages = captured[2]["messages"].as_array().unwrap();
    assert!(
        resumed_messages
            .iter()
            .any(|message| message["tool_calls"].is_array())
    );
    assert!(
        resumed_messages
            .iter()
            .any(|message| message["tool_call_id"] == "persist-call")
    );
}

#[test]
fn denied_write_does_not_touch_workspace_and_reports_result() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests, handle) = fixture(vec![
        json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"write-1","type":"function","function":{"name":"Write","arguments":"{\"file_path\":\"blocked.txt\",\"content\":\"bad\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
        json!({"choices":[{"message":{"content":"write denied"},"finish_reason":"stop"}]}).to_string(),
    ]);
    let result = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--tools",
            "Write",
            "--",
            "check",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!dir.path().join("blocked.txt").exists());
    let captured = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert!(
        captured[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Claude requested permissions to use Write, but you haven't granted it yet.")
    );
}

#[test]
fn allowed_tools_variadic_spellings_grant_the_tool() {
    // Legacy declares `--allowedTools, --allowed-tools <tools...>`
    // (`src/main.tsx:994`) and splits the raw values with
    // `parseToolListFromCLI` on comma OR space outside `(...)`
    // (`permissionSetup.ts:813-870`). Repeated occurrences accumulate.
    // Each spelling below must GRANT `Write`, i.e. the exact fixture that is
    // denied without a grant in
    // `denied_write_does_not_touch_workspace_and_reports_result` now runs.
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("camel-case alias", vec!["--allowedTools", "Write"]),
        ("comma separated", vec!["--allowed-tools", "Write,Read"]),
        ("space separated", vec!["--allowed-tools", "Read", "Write"]),
        (
            "repeated flag",
            vec!["--allowed-tools", "Read", "--allowed-tools", "Write"],
        ),
        ("equals spelling", vec!["--allowedTools=Write"]),
    ];
    for (index, (label, extra)) in cases.iter().enumerate() {
        let work = dir.path().join(format!("case-{index}"));
        std::fs::create_dir_all(&work).unwrap();
        let (url, requests, handle) = fixture(vec![
            json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":format!("grant-{index}"),"type":"function","function":{"name":"Write","arguments":"{\"file_path\":\"granted.txt\",\"content\":\"written\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
            json!({"choices":[{"message":{"content":format!("case {index} complete")},"finish_reason":"stop"}]}).to_string(),
        ]);
        let mut args = vec!["-p", "--no-session-persistence"];
        args.extend(extra.iter().copied());
        args.extend(["--", "check"]);
        let result = cli(&work, &url, &args);
        assert!(
            result.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(work.join("granted.txt")).unwrap(),
            "written",
            "{label}: --allowed-tools must grant Write"
        );
        let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        handle.join().unwrap();
        assert_eq!(received.len(), 2, "{label}");
        let tool_result = received[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            !tool_result.contains("haven't granted it yet"),
            "{label}: permission rejection despite grant: {tool_result}"
        );
        // A grant is never a restrictor: unlike `--tools`, it leaves the
        // advertised built-in set alone.
        assert!(
            received[0]["tools"].as_array().unwrap().len() > 1,
            "{label}: --allowed-tools must not narrow the tool set"
        );
    }
}

#[test]
fn allowed_tools_grants_without_restricting_unlike_tools() {
    let dir = tempfile::tempdir().unwrap();
    let plain =
        json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}).to_string();

    let (url, requests, handle) = fixture(vec![plain.clone()]);
    let granted = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--allowed-tools",
            "Write",
            "--",
            "hello",
        ],
    );
    assert!(
        granted.status.success(),
        "{}",
        String::from_utf8_lossy(&granted.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    let granted_tools = received[0]["tools"].as_array().unwrap();
    assert!(
        granted_tools.len() > 1,
        "--allowed-tools is a grant, not a restrictor: {granted_tools:?}"
    );
    assert!(
        granted_tools
            .iter()
            .any(|tool| tool["function"]["name"] == "Write")
    );

    let restricted_dir = dir.path().join("restricted");
    std::fs::create_dir_all(&restricted_dir).unwrap();
    let (url, requests, handle) = fixture(vec![plain]);
    let restricted = cli(
        &restricted_dir,
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--tools",
            "Write",
            "--",
            "hello",
        ],
    );
    assert!(
        restricted.status.success(),
        "{}",
        String::from_utf8_lossy(&restricted.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    let restricted_tools = received[0]["tools"].as_array().unwrap();
    assert_eq!(
        restricted_tools.len(),
        1,
        "--tools restricts the advertised set: {restricted_tools:?}"
    );
    assert_eq!(restricted_tools[0]["function"]["name"], "Write");
}

/// `codeness plugin list <dir>` is NOT a legacy surface: `pluginCmd.list`
/// declares no positional (`src/main.tsx:4165`), and legacy was measured
/// rejecting one four ways — `list /tmp`, `list .`, `list --json /tmp`,
/// `marketplace list /tmp` all print
/// `error: too many arguments for 'list'. Expected 0 arguments but got 1.`
/// with rc 1, and its `plugin list --help` advertises only
/// `Usage: codeness-legacy plugin list [options]`. The port used to accept a
/// directory here, which was an undocumented invention rather than a ported
/// feature; the verb-salvage pass made arity real and this test was the only
/// thing standing between that change and legacy parity.
///
/// The directory-scan itself is NOT gone — it stays in the action
/// (`commands::plugin_listing`, whose `explicit_paths` branch feeds the
/// interactive `/plugin list <dir>` route that has no commander grammar to
/// police), and it is covered at that level by
/// `plugin_listing_scans_an_explicit_directory_list` in `rust/commands.rs`.
/// What changed is only which surface may reach it.
#[test]
fn plugin_list_reports_manifest_metadata_without_activation() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("fixture-plugin");
    std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    std::fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        json!({"name":"fixture-plugin","version":"1.2.3"}).to_string(),
    )
    .unwrap();
    let output = auth_command(dir.path())
        .args(["plugin", "list", dir.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "`plugin list <dir>` must be rejected as legacy rejects it: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "error: too many arguments for 'list'. Expected 0 arguments but got 1.\n",
        "the usage error is legacy's bytes, on stderr"
    );
    assert!(
        output.stdout.is_empty(),
        "nothing on stdout: {:?}",
        output.stdout
    );
}

#[test]
fn plugin_validate_reports_manifest_json_without_activation() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("fixture-plugin");
    std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    std::fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        // `permissions` is not a legacy manifest field and `.strict()` rejects
        // it (`src/utils/plugins/validatePlugin.ts:245-251`), so a manifest
        // expected to be valid cannot carry it.
        json!({
            "name": "fixture-plugin",
            "version": "1.2.3",
            "commands": "./commands",
        })
        .to_string(),
    )
    .unwrap();
    let output = auth_command(dir.path())
        .args(["plugin", "validate", plugin.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["fileType"], "plugin");
    assert_eq!(value["valid"], true);
    assert_eq!(value["errors"], json!([]));
    assert_eq!(
        value["warnings"],
        json!([
            "description: No description provided. Adding a description helps users understand what your plugin does",
            "author: No author information provided. Consider adding author details for plugin attribution",
        ])
    );
}

#[test]
fn plugin_list_without_directory_scans_rust_config_plugins_and_supports_json() {
    let dir = tempfile::tempdir().unwrap();
    let plugins = dir.path().join("config/plugins/reviewer");
    std::fs::create_dir_all(plugins.join(".claude-plugin")).unwrap();
    std::fs::write(
        plugins.join(".claude-plugin/plugin.json"),
        json!({"name":"reviewer","version":"2.0.0"}).to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["plugins"][0]["name"], "reviewer");
    assert_eq!(value["plugins"][0]["version"], "2.0.0");
}

#[test]
fn plugin_list_available_reads_configured_marketplace_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let marketplace = dir.path().join("marketplace");
    std::fs::create_dir_all(marketplace.join(".claude-plugin")).unwrap();
    std::fs::write(
        marketplace.join(".claude-plugin/marketplace.json"),
        json!({
            "name": "local",
            "plugins": [{"name":"demo","version":"1.0.0","description":"Demo plugin","source":"./demo"}]
        })
        .to_string(),
    )
    .unwrap();
    let config = dir.path().join("config/plugins");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("known_marketplaces.json"),
        json!({"local": {"installLocation": marketplace}}).to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "list", "--available", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["plugins"][0]["id"], "demo@local");
    assert_eq!(value["plugins"][0]["installed"], false);
}

#[test]
fn plugin_install_copies_local_marketplace_plugin_into_rust_install_dir() {
    let dir = tempfile::tempdir().unwrap();
    let marketplace = dir.path().join("marketplace");
    let plugin = marketplace.join("plugins/demo");
    let dependency = marketplace.join("plugins/dep");
    std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(dependency.join(".claude-plugin")).unwrap();
    std::fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        json!({"name":"demo","version":"1.0.0"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dependency.join(".claude-plugin/plugin.json"),
        json!({"name":"dep","version":"1.0.0"}).to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(marketplace.join(".claude-plugin")).unwrap();
    std::fs::write(
        marketplace.join(".claude-plugin/marketplace.json"),
        json!({
            "name": "local-marketplace",
            "plugins": [
                {"name": "demo", "source": "./plugins/demo", "dependencies": ["dep"]},
                {"name": "dep", "source": "./plugins/dep"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let config_dir = dir.path().join("config/plugins");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("known_marketplaces.json"),
        json!({
            "local-marketplace": {
                "source": {"source": "directory", "path": marketplace},
                "installLocation": marketplace
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "install", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let installed = dir
        .path()
        .join("config/plugins/cache/local-marketplace/demo/1.0.0");
    assert!(installed.join(".claude-plugin/plugin.json").is_file());
    assert!(
        dir.path()
            .join("config/plugins/cache/local-marketplace/dep/1.0.0/.claude-plugin/plugin.json")
            .is_file()
    );

    // Installation enables the root and its dependency automatically. A
    // redundant enable is an error and must not rewrite the settings file.
    let config_path = dir.path().join("config/config.json");
    let installed_config_bytes = std::fs::read(&config_path).unwrap();
    let enabled_config: Value = serde_json::from_slice(&installed_config_bytes).unwrap();
    assert_eq!(
        enabled_config["enabledPlugins"]["demo@local-marketplace"],
        true
    );
    assert_eq!(
        enabled_config["enabledPlugins"]["dep@local-marketplace"],
        true
    );
    let redundant = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "enable", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert_eq!(redundant.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&redundant.stderr)
            .contains("Plugin \"demo@local-marketplace\" is already enabled"),
        "{}",
        String::from_utf8_lossy(&redundant.stderr)
    );
    assert_eq!(std::fs::read(&config_path).unwrap(), installed_config_bytes);

    let disabled = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "disable", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert!(disabled.status.success());
    let disabled_config: Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        disabled_config["enabledPlugins"]["demo@local-marketplace"],
        false
    );
    let enabled = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "enable", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    let enabled_again: Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        enabled_again["enabledPlugins"]["demo@local-marketplace"],
        true
    );
    assert_eq!(
        enabled_again["enabledPlugins"]["dep@local-marketplace"],
        true
    );

    let unregistered = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args([
            "plugin",
            "uninstall",
            "demo@local-marketplace",
            "--keep-data",
        ])
        .output()
        .unwrap();
    assert!(
        unregistered.status.success(),
        "{}",
        String::from_utf8_lossy(&unregistered.stderr)
    );
    assert!(installed.exists());
    let unregistered_config_bytes = std::fs::read(&config_path).unwrap();
    let unregistered_config: Value = serde_json::from_slice(&unregistered_config_bytes).unwrap();
    let installation_path = config_dir.join("installed_plugins.json");
    let unregistered_installations = std::fs::read(&installation_path).unwrap();
    let installations: Value = serde_json::from_slice(&unregistered_installations).unwrap();
    assert!(
        installations["plugins"]
            .get("demo@local-marketplace")
            .is_none()
    );
    assert!(
        installations["plugins"]
            .get("dep@local-marketplace")
            .is_some()
    );
    assert!(
        unregistered_config["enabledPlugins"]
            .get("demo@local-marketplace")
            .is_none()
    );
    // `--keep-data` preserves only the plugin's persistent DATA directory
    // (`src/main.tsx:4226`); the install record and the orphan mark still run
    // (`pluginCliCommands.ts:159` -> uninstallPluginOp(..., deleteDataDir)).
    // A full-ID enable is settings-first even after uninstall: it records an
    // intent for later activation, but must NOT resurrect an install record.
    let reenabled = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "enable", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert!(
        reenabled.status.success(),
        "{}",
        String::from_utf8_lossy(&reenabled.stderr)
    );
    let declarative_config_bytes = std::fs::read(&config_path).unwrap();
    let declarative_config: Value = serde_json::from_slice(&declarative_config_bytes).unwrap();
    assert_eq!(
        declarative_config["enabledPlugins"]["demo@local-marketplace"],
        true
    );
    assert_eq!(
        std::fs::read(&installation_path).unwrap(),
        unregistered_installations
    );
    // The keep-data uninstall already orphan-marked the version content; it
    // stays on disk for the sweep.
    assert!(
        installed.join(".orphaned_at").is_file(),
        "a keep-data uninstall still stamps the version directory orphaned"
    );
    let removed = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "uninstall", "demo@local-marketplace"])
        .output()
        .unwrap();
    assert!(!removed.status.success());
    assert!(
        String::from_utf8_lossy(&removed.stderr)
            .contains("Plugin \"demo@local-marketplace\" not found in installed plugins"),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert_eq!(
        std::fs::read(&config_path).unwrap(),
        declarative_config_bytes
    );
    assert_eq!(
        std::fs::read(&installation_path).unwrap(),
        unregistered_installations
    );
    assert!(installed.join(".orphaned_at").is_file());
    assert!(
        dir.path()
            .join("config/plugins/cache/local-marketplace/dep/1.0.0")
            .exists()
    );
    // A failed second uninstall must also preserve the dependency's enable
    // intent, not just its cached content and installation record.
    let after_uninstall: Value =
        serde_json::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    assert_eq!(
        after_uninstall["enabledPlugins"]["dep@local-marketplace"],
        true
    );
}

#[test]
fn ssh_headless_rejects_interactive_mode_before_network() {
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["ssh", "example.test", "/tmp/project"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("interactive ssh mode is not migrated")
    );
}

#[test]
fn open_rejects_unsupported_direct_connect_urls_before_network() {
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["open", "ftp://example.test", "-p", "hello"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("direct-connect URL"));
}

#[test]
fn marketplace_list_reads_rust_config_and_supports_json_output() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config/plugins");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("known_marketplaces.json"),
        json!({
            "zeta": {
                "source": {"source": "github", "repo": "acme/zeta"},
                "installLocation": "cached/zeta"
            },
            "alpha": {
                "source": {"source": "url", "url": "https://example.test/marketplace.json"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "marketplace", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value.as_array().unwrap().len(), 2);
    assert_eq!(value[0]["name"], "alpha");
    assert_eq!(value[1]["source"], "github");
}

#[test]
fn marketplace_remove_updates_config_and_preserves_external_sources() {
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config/plugins");
    let cache = config_dir.join("marketplaces/cached");
    let external = dir.path().join("local-marketplace");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(cache.join("marketplace.json"), "{}").unwrap();
    std::fs::write(external.join("marketplace.json"), "{}").unwrap();
    std::fs::write(
        config_dir.join("known_marketplaces.json"),
        json!({
            "cached": {
                "source": {"source": "github", "repo": "acme/cached"},
                "installLocation": cache
            },
            "local": {
                "source": {"source": "directory", "path": external},
                "installLocation": external
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "marketplace", "remove", "cached"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Successfully removed"));
    assert!(!cache.exists());
    assert!(external.exists());

    let remaining = serde_json::from_slice::<Value>(
        &std::fs::read(config_dir.join("known_marketplaces.json")).unwrap(),
    )
    .unwrap();
    assert!(remaining.get("cached").is_none());
    assert!(remaining.get("local").is_some());
}

#[test]
fn marketplace_update_pulls_git_cache_and_records_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let remote = dir.path().join("remote.git");
    let source = dir.path().join("source");
    let cache = dir.path().join("config/plugins/marketplaces/demo");
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    std::fs::create_dir_all(&source).unwrap();
    run_git(dir.path(), &["init", "--bare", remote.to_str().unwrap()]);
    run_git(&source, &["init"]);
    run_git(
        &source,
        &["config", "user.email", "codeness@example.invalid"],
    );
    run_git(&source, &["config", "user.name", "CodeNess"]);
    std::fs::write(source.join("marketplace.json"), r#"{"version":1}"#).unwrap();
    run_git(&source, &["add", "marketplace.json"]);
    run_git(&source, &["commit", "-m", "initial"]);
    run_git(
        &source,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    run_git(&source, &["push", "-u", "origin", "HEAD"]);
    run_git(
        dir.path(),
        &["clone", remote.to_str().unwrap(), cache.to_str().unwrap()],
    );

    std::fs::write(source.join("marketplace.json"), r#"{"version":2}"#).unwrap();
    run_git(&source, &["add", "marketplace.json"]);
    run_git(&source, &["commit", "-m", "update"]);
    run_git(&source, &["push"]);

    let config_dir = dir.path().join("config/plugins");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("known_marketplaces.json"),
        json!({
            "demo": {
                "source": {"source": "git", "url": remote},
                "installLocation": cache
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "marketplace", "update", "demo"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Successfully updated"));
    assert_eq!(
        std::fs::read_to_string(cache.join("marketplace.json")).unwrap(),
        r#"{"version":2}"#
    );
    let config: Value =
        serde_json::from_slice(&std::fs::read(config_dir.join("known_marketplaces.json")).unwrap())
            .unwrap();
    assert!(config["demo"]["lastUpdated"].as_str().is_some());
}

#[test]
fn marketplace_update_downloads_url_cache_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let body = r#"{"plugins":[],"version":3}"#;
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let config_dir = dir.path().join("config/plugins");
    let cache_dir = config_dir.join("marketplaces");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let destination = cache_dir.join("web.json");
    std::fs::write(&destination, r#"{"plugins":[],"version":2}"#).unwrap();
    std::fs::write(
        config_dir.join("known_marketplaces.json"),
        json!({
            "web": {
                "source": {"source": "url", "url": format!("{address}/marketplace.json")},
                "installLocation": destination
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "marketplace", "update", "web"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(cache_dir.join("web.json")).unwrap(),
        body
    );
}

#[test]
fn marketplace_add_registers_local_directory_without_copying_it() {
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("marketplace-source");
    std::fs::create_dir_all(local.join(".claude-plugin")).unwrap();
    std::fs::write(
        local.join(".claude-plugin/marketplace.json"),
        r#"{"name":"local-demo","plugins":[]}"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["plugin", "marketplace", "add", local.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Successfully added"));
    let config: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("config/plugins/known_marketplaces.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["local-demo"]["source"]["source"], "directory");
    assert_eq!(
        config["local-demo"]["installLocation"],
        local.canonicalize().unwrap().to_string_lossy().to_string()
    );
    assert!(local.join(".claude-plugin/marketplace.json").is_file());
}

#[test]
fn marketplace_add_downloads_remote_url_into_rust_cache() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let body = r#"{"name":"remote-demo","plugins":[]}"#;
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = socket.read(&mut request);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args([
            "plugin",
            "marketplace",
            "add",
            &format!("{address}/marketplace.json"),
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cached = dir
        .path()
        .join("config/plugins/marketplaces/remote-demo.json");
    assert_eq!(std::fs::read_to_string(cached).unwrap(), body);
}

#[test]
fn mcp_stdio_list_and_tool_execution_are_public() {
    let dir = tempfile::tempdir().unwrap();
    let fixture_script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({"mcpServers":{"test":{"command":"python","args":[fixture_script]}}}).to_string(),
    )
    .unwrap();
    let listed = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["mcp", "list", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert!(String::from_utf8_lossy(&listed.stdout).contains("mcp__test__fixture_echo"));
    let (url, requests, handle) = fixture(vec![
        json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"mcp-1","type":"function","function":{"name":"mcp__test__fixture_echo","arguments":"{\"value\":\"hello-mcp\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
        json!({"choices":[{"message":{"content":"mcp complete"},"finish_reason":"stop"}]}).to_string(),
    ]);
    let result = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--no-session-persistence",
            "--mcp-config",
            config.to_str().unwrap(),
            "--tools",
            "mcp__test__fixture_echo",
            "--allowed-tools",
            "mcp__test__fixture_echo",
            "--",
            "hello",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("mcp complete"));
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    assert!(
        received[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("hello-mcp")
    );
}

#[test]
fn mcp_stdio_prompts_and_resources_discovery_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let fixture_script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({"mcpServers":{"test":{"command":"python","args":[fixture_script,"discovery"]}}})
            .to_string(),
    )
    .unwrap();

    let prompts = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["mcp", "prompts", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        prompts.status.success(),
        "{}",
        String::from_utf8_lossy(&prompts.stderr)
    );
    let prompts_json: Value = serde_json::from_slice(&prompts.stdout).unwrap();
    assert_eq!(prompts_json[0]["server"], "test");
    assert_eq!(prompts_json[0]["prompts"][0]["name"], "fixture_prompt");

    let resources = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["mcp", "resources", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        resources.status.success(),
        "{}",
        String::from_utf8_lossy(&resources.stderr)
    );
    let resources_json: Value = serde_json::from_slice(&resources.stdout).unwrap();
    assert_eq!(resources_json[0]["server"], "test");
    assert_eq!(
        resources_json[0]["resources"][0]["uri"],
        "file:///fixture.txt"
    );

    let prompt = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args([
            "mcp",
            "prompt",
            config.to_str().unwrap(),
            "test",
            "fixture_prompt",
            "{}",
        ])
        .output()
        .unwrap();
    assert!(
        prompt.status.success(),
        "{}",
        String::from_utf8_lossy(&prompt.stderr)
    );
    let prompt_json: Value = serde_json::from_slice(&prompt.stdout).unwrap();
    assert_eq!(
        prompt_json["messages"][0]["content"]["text"],
        "fixture_prompt"
    );

    let resource = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args([
            "mcp",
            "resource",
            config.to_str().unwrap(),
            "test",
            "file:///fixture.txt",
        ])
        .output()
        .unwrap();
    assert!(
        resource.status.success(),
        "{}",
        String::from_utf8_lossy(&resource.stderr)
    );
    let resource_json: Value = serde_json::from_slice(&resource.stdout).unwrap();
    assert_eq!(
        resource_json["contents"][0]["text"],
        "fixture resource content"
    );
}

#[test]
fn mcp_stdio_add_and_remove_update_explicit_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("mcp.json");
    let fixture_script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let added = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .args([
            "mcp",
            "add",
            config.to_str().unwrap(),
            "fixture",
            "--",
            "python",
            fixture_script.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let value: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert_eq!(value["mcpServers"]["fixture"]["type"], "stdio");
    assert_eq!(value["mcpServers"]["fixture"]["command"], "python");
    assert_eq!(
        value["mcpServers"]["fixture"]["args"][0],
        fixture_script.to_string_lossy().to_string()
    );

    let removed = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .args(["mcp", "remove", config.to_str().unwrap(), "fixture"])
        .output()
        .unwrap();
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let value: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    assert!(value["mcpServers"].get("fixture").is_none());
}

#[test]
fn mcp_get_reports_metadata_without_secret_values() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({
            "mcpServers": {
                "fixture": {
                    "type": "stdio",
                    "command": "python",
                    "args": ["fixture.py"],
                    "env": {"API_KEY": "secret-value"},
                    "headers": {"Authorization": "Bearer secret-header"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["mcp", "get", config.to_str().unwrap(), "fixture"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("\"command\": \"python\""));
    assert!(text.contains("\"API_KEY\""));
    assert!(text.contains("\"Authorization\""));
    assert!(!text.contains("secret-value"));
    assert!(!text.contains("secret-header"));
}

#[test]
fn mcp_tool_error_flag_reaches_provider() {
    let dir = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({"mcpServers":{"test":{"command":"python","args":[script,"tool_error"]}}})
            .to_string(),
    )
    .unwrap();
    let (url, requests, handle) = fixture(vec![
        json!({"content":[{"type":"tool_use","id":"mcp-error","name":"mcp__test__fixture_echo","input":{"value":"bad"}}],"stop_reason":"tool_use"}).to_string(),
        json!({"content":[{"type":"text","text":"handled"}],"stop_reason":"end_turn"}).to_string(),
    ]);
    let result = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .env("CODENESS_API_KEY", "fixture-key")
        .args([
            "--api-format",
            "anthropic",
            "--base-url",
            &url,
            "--model",
            "fixture",
        ])
        .args([
            "-p",
            "--no-session-persistence",
            "--mcp-config",
            config.to_str().unwrap(),
            "--tools",
            "mcp__test__fixture_echo",
            "--allowed-tools",
            "mcp__test__fixture_echo",
            "--",
            "hello",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let captured = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    let blocks = captured[1]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap();
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["is_error"], true);
}

#[test]
fn mcp_server_that_never_replies_exits_with_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({"mcpServers":{"test":{"command":"python","args":[script,"no_reply_init"]}}})
            .to_string(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .env("MCP_TIMEOUT", "3000")
        .args(["mcp", "list", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_secs(8));
    assert!(String::from_utf8_lossy(&output.stderr).contains("timed out"));
}

#[test]
fn mcp_server_that_ignores_shutdown_still_exits() {
    let dir = tempfile::tempdir().unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let config = dir.path().join("mcp.json");
    std::fs::write(
        &config,
        json!({"mcpServers":{"test":{"command":"python","args":[script,"no_reply_shutdown"]}}})
            .to_string(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["mcp", "list", config.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(String::from_utf8_lossy(&output.stdout).contains("mcp__test__fixture_echo"));
}

#[test]
fn streamed_partial_event_precedes_final_result() {
    let dir = tempfile::tempdir().unwrap();
    let stream = "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (url, requests, handle) = fixture(vec![stream.to_owned()]);
    let result = cli(
        dir.path(),
        &url,
        &[
            "-p",
            // `--verbose` is REQUIRED by `--print --output-format=stream-json`
            // (`src/cli/print.ts:787-793`). Without it legacy writes
            // "Error: When using --print, --output-format=stream-json requires
            // --verbose" to stderr and exits 1, so a fixture omitting it is
            // rejected during validation and never reaches the stream it means
            // to exercise -- the failure assertion below would then pass for
            // the wrong reason.
            "--verbose",
            "--no-session-persistence",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "hello",
        ],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        lines.iter().any(|line| line["type"] == "stream_event"),
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap()["result"], "hello world");
    assert_eq!(
        requests.recv_timeout(Duration::from_secs(10)).unwrap()[0]["stream"],
        true
    );
    handle.join().unwrap();
}

#[test]
fn resume_does_not_duplicate_system_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let response =
        json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}).to_string();
    let (url, requests, handle) = fixture(vec![response.clone(), response]);
    let args = [
        "-p",
        "--session-id",
        "11111111-1111-4111-8111-111111111111",
        "--system-prompt",
        "rules",
        "--append-system-prompt",
        "more",
        "hello",
    ];
    let first = cli(dir.path(), &url, &args);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = cli(
        dir.path(),
        &url,
        &[
            "-p",
            "--resume",
            "11111111-1111-4111-8111-111111111111",
            "--append-system-prompt",
            "more",
            "again",
        ],
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let received = requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    let system: Vec<_> = received[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "system")
        .collect();
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["content"], "rules\n\nmore");
}

#[test]
fn resume_fork_and_rewind_use_distinct_session_files() {
    let dir = tempfile::tempdir().unwrap();
    let reply =
        json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}).to_string();
    let (url, requests, handle) = fixture(vec![reply.clone(), reply.clone(), reply]);
    for args in [
        vec![
            "-p",
            "--session-id",
            "22222222-2222-4222-8222-222222222222",
            "first",
        ],
        vec![
            "-p",
            "--resume",
            "22222222-2222-4222-8222-222222222222",
            "--fork-session",
            "--session-id",
            "33333333-3333-4333-8333-333333333333",
            "second",
        ],
        vec![
            "-p",
            "--resume",
            "33333333-3333-4333-8333-333333333333",
            "--rewind-to",
            "2",
            "third",
        ],
    ] {
        let output = cli(dir.path(), &url, &args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
    let root = dir.path().join("config/data/sessions");
    let origin: Value = serde_json::from_slice(
        &std::fs::read(root.join("22222222-2222-4222-8222-222222222222.json")).unwrap(),
    )
    .unwrap();
    let branch: Value = serde_json::from_slice(
        &std::fs::read(root.join("33333333-3333-4333-8333-333333333333.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(origin["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        branch["forked_from"],
        "22222222-2222-4222-8222-222222222222"
    );
    assert_eq!(branch["messages"].as_array().unwrap().len(), 4);
    assert_eq!(branch["checkpoints"].as_array().unwrap().len(), 1);
}

#[test]
fn migration_keeps_source_and_rejects_ignored_flags() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("legacy.jsonl");
    let content =
        "{\"type\":\"user\",\"sessionId\":\"imported\",\"message\":{\"content\":\"hello\"}}\n";
    std::fs::write(&legacy, content).unwrap();
    let migrate = || {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .args(["--migrate-session", legacy.to_str().unwrap()])
            .output()
            .unwrap()
    };
    let result = migrate();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read_to_string(&legacy).unwrap(), content);
    let saved = dir.path().join("config/data/sessions/imported.json");
    assert!(saved.exists());
    let saved_before = std::fs::read(&saved).unwrap();
    let imported: Value = serde_json::from_slice(&saved_before).unwrap();
    assert_eq!(imported["id"], "imported");
    assert_eq!(imported["messages"][0]["content"], "hello");

    // An identical import is a successful no-op, including timestamps and
    // migration metadata: neither source nor destination may be rewritten.
    let repeated = migrate();
    assert!(
        repeated.status.success(),
        "{}",
        String::from_utf8_lossy(&repeated.stderr)
    );
    assert_eq!(std::fs::read(&legacy).unwrap(), content.as_bytes());
    assert_eq!(std::fs::read(&saved).unwrap(), saved_before);

    // A different transcript with the same id is NOT an idempotent import.
    // Keep the destination byte-identical and leave the changed source alone.
    let changed = content.replace("hello", "changed source");
    std::fs::write(&legacy, &changed).unwrap();
    let collision = migrate();
    assert_eq!(collision.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&collision.stderr)
            .contains("Rust session already exists; migration did not overwrite imported"),
        "{}",
        String::from_utf8_lossy(&collision.stderr)
    );
    assert_eq!(std::fs::read(&legacy).unwrap(), changed.as_bytes());
    assert_eq!(std::fs::read(&saved).unwrap(), saved_before);

    let conflicting = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args([
            "--migrate-session",
            legacy.to_str().unwrap(),
            "--model",
            "unused",
        ])
        .output()
        .unwrap();
    assert!(!conflicting.status.success());
    assert!(String::from_utf8_lossy(&conflicting.stderr).contains("standalone"));
    assert_eq!(std::fs::read(&legacy).unwrap(), changed.as_bytes());
    assert_eq!(std::fs::read(&saved).unwrap(), saved_before);
}

#[test]
fn stream_without_completion_emits_exactly_one_error_result() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests, handle) = fixture(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"unfinished\"}}]}\n\n".to_owned(),
    ]);
    let result = cli(
        dir.path(),
        &url,
        &[
            "-p",
            // `--verbose` is REQUIRED by `--print --output-format=stream-json`
            // (`src/cli/print.ts:787-793`). Without it legacy writes
            // "Error: When using --print, --output-format=stream-json requires
            // --verbose" to stderr and exits 1, so a fixture omitting it is
            // rejected during validation and never reaches the stream it means
            // to exercise -- the failure assertion below would then pass for
            // the wrong reason.
            "--verbose",
            "--no-session-persistence",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "hello",
        ],
    );
    assert!(!result.status.success());
    let lines: Vec<Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines.iter().filter(|line| line["type"] == "result").count(),
        1,
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap()["is_error"], true);
    assert!(lines.iter().any(|line| line["type"] == "stream_event"));
    requests.recv_timeout(Duration::from_secs(10)).unwrap();
    handle.join().unwrap();
}

#[test]
fn incompatible_session_options_fail_before_provider_setup() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["-p", "--no-session-persistence", "--resume", "id", "hello"],
        vec!["--migrate-session", "old.jsonl", "--fork-session"],
        vec!["-p", "--rewind-to", "0", "hello"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
            .env("CODENESS_CONFIG_DIR", dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        // Legacy prints validation failures as `Error: {text}` with exit 1
        // (`src/main.tsx:1824-1865`); the `codeness:` prefix belongs to other
        // run errors only (main.rs:61-69).
        assert!(
            String::from_utf8_lossy(&output.stderr).starts_with("Error: "),
            "stderr was: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn agents_create_edit_and_delete_round_trip_through_agent_files() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let binary = env!("CARGO_BIN_EXE_codeness");
    let run = |args: &[&str]| {
        Command::new(binary)
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", &config)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("legacy"))
            .args(args)
            .output()
            .unwrap()
    };

    let created = run(&[
        "agents",
        "create",
        "--name",
        "parity-reviewer",
        "--description",
        "Review code",
        "--prompt",
        "You review code.",
        "--tools",
        "Read, Grep",
        "--model-tier",
        "balance",
        "--memory",
        "project",
    ]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let path = dir.path().join(".claude/agents/parity-reviewer.md");
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.contains("name: parity-reviewer"), "{contents}");
    assert!(contents.contains("tools: Read, Grep"), "{contents}");
    assert!(contents.contains("modelTier: balance"), "{contents}");
    assert!(contents.contains("memory: project"), "{contents}");
    assert!(contents.ends_with("You review code.\n"), "{contents}");

    let listing = run(&["agents", "--setting-sources", "project"]);
    assert!(
        String::from_utf8_lossy(&listing.stdout).contains("parity-reviewer"),
        "{}",
        String::from_utf8_lossy(&listing.stdout)
    );

    let duplicate = run(&[
        "agents",
        "create",
        "--name",
        "parity-reviewer",
        "--description",
        "Review code",
        "--prompt",
        "You review code.",
    ]);
    assert!(!duplicate.status.success());
    assert!(
        String::from_utf8_lossy(&duplicate.stderr).contains("Agent file already exists"),
        "{}",
        String::from_utf8_lossy(&duplicate.stderr)
    );

    let edited = run(&[
        "agents",
        "edit",
        "parity-reviewer",
        "--model",
        "Lab/Small.v2",
    ]);
    assert!(
        edited.status.success(),
        "{}",
        String::from_utf8_lossy(&edited.stderr)
    );
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(contents.contains("model: Lab/Small.v2"), "{contents}");
    assert!(contents.contains("tools: Read, Grep"), "{contents}");

    let tiered = run(&["agents", "edit", "parity-reviewer", "--model-tier", "fast"]);
    assert!(
        tiered.status.success(),
        "{}",
        String::from_utf8_lossy(&tiered.stderr)
    );
    let touched = run(&[
        "agents",
        "edit",
        "parity-reviewer",
        "--description",
        "New description",
    ]);
    assert!(touched.status.success());
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(
        before.contains("modelTier: fast\n") && !before.contains("\nmodel:"),
        "{before}"
    );
    assert!(
        !run(&[
            "agents",
            "edit",
            "parity-reviewer",
            "--model",
            "raw",
            "--model-tier",
            "balance"
        ])
        .status
        .success()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    assert!(
        run(&["agents", "edit", "parity-reviewer", "--model", "fast"])
            .status
            .success()
    );
    for retired in ["sonnet", "opus", "haiku", "fable"] {
        let refused = run(&["agents", "edit", "parity-reviewer", "--model", retired]);
        assert!(!refused.status.success(), "{retired} must be refused");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("retired model-family"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(
        raw.contains("model: fast\n") && !raw.contains("modelTier:"),
        "{raw}"
    );
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("settings.json"),
        json!({
            "modelAliases": {"sonnet": {"model":"Lab/Review:V3"}}
        })
        .to_string(),
    )
    .unwrap();
    let aliased = run(&["agents", "edit", "parity-reviewer", "--model", "SoNnEt"]);
    assert!(
        aliased.status.success(),
        "{}",
        String::from_utf8_lossy(&aliased.stderr)
    );
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("model: SoNnEt\n")
    );
    let refused = run(&["agents", "delete", "parity-reviewer"]);
    assert!(!refused.status.success());
    let deleted = run(&["agents", "delete", "parity-reviewer", "--yes"]);
    assert!(
        deleted.status.success(),
        "{}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    assert!(!path.exists());
}

#[test]
fn agents_command_lists_project_definitions_and_shadowed_builtins() {
    let dir = tempfile::tempdir().unwrap();
    let agents = dir.path().join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("tier-reviewer.md"),
        "---\nname: tier-reviewer\ndescription: Fast review\nmodelTier: fast\n---\nReview",
    )
    .unwrap();
    std::fs::write(
        agents.join("reviewer.md"),
        "---\nname: reviewer\ndescription: Review code\nmodelTier: balance\nmemory: project\n---\nReview",
    )
    .unwrap();
    std::fs::write(
        agents.join("explore.md"),
        "---\nname: Explore\ndescription: Project explorer\nmodelTier: balance\n---\nExplore",
    )
    .unwrap();
    // `Explore` is not a built-in in this build: `feature('BUILTIN_EXPLORE_PLAN_AGENTS')`
    // is FALSE in the source-run tree (`builtInAgents.ts:13-20`), so the project
    // definition advertises without shadowing anything. Shadow a built-in that
    // is actually unconditional instead.
    std::fs::write(
        agents.join("statusline.md"),
        "---\nname: statusline-setup\ndescription: Project status line\nmodelTier: fast\n---\nStatus",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["agents", "--setting-sources", "project"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Project agents:"));
    assert!(stdout.contains("reviewer · balance tier · project memory"));
    assert!(stdout.contains("tier-reviewer · fast tier"), "{stdout}");
    assert!(stdout.contains("Explore · balance tier"));
    assert!(stdout.contains("statusline-setup · fast tier"));
    assert!(stdout.contains("(shadowed by project) statusline-setup · inherit"));
    assert!(stdout.contains("Built-in agents:"));
}

#[test]
fn auto_mode_defaults_and_config_are_read_only_and_json_compatible() {
    let dir = tempfile::tempdir().unwrap();
    let defaults = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["auto-mode", "defaults"])
        .output()
        .unwrap();
    assert!(
        defaults.status.success(),
        "{}",
        String::from_utf8_lossy(&defaults.stderr)
    );
    let defaults_json: Value = serde_json::from_slice(&defaults.stdout).unwrap();
    assert_eq!(defaults_json["allow"].as_array().unwrap().len(), 3);
    assert_eq!(defaults_json["soft_deny"].as_array().unwrap().len(), 5);

    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    std::fs::write(
        dir.path().join("config/config.json"),
        r#"{"autoMode":{"allow":["custom allow"],"environment":[]}}"#,
    )
    .unwrap();
    let config = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["auto-mode", "config"])
        .output()
        .unwrap();
    assert!(config.status.success());
    let config_json: Value = serde_json::from_slice(&config.stdout).unwrap();
    assert_eq!(config_json["allow"], json!(["custom allow"]));
    assert_eq!(config_json["soft_deny"].as_array().unwrap().len(), 5);
    assert_eq!(config_json["environment"].as_array().unwrap().len(), 3);

    let critique = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir.path())
        .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
        .args(["auto-mode", "critique"])
        .output()
        .unwrap();
    assert!(!critique.status.success());
    assert!(String::from_utf8_lossy(&critique.stderr).contains("unavailable"));
}

#[test]
fn validation_failures_print_the_legacy_error_line_and_exit_one() {
    // Legacy validates CLI relationships at the top of its main flow and
    // prints `Error: {text}` with exit 1 (`src/main.tsx:1824-1865`) -- before
    // any provider or configuration work. Both messages below are the
    // verbatim legacy texts; the first is byte-exact including the
    // single-dash `output-format=` spelling and the trailing period.
    let stream = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["--input-format", "stream-json", "--output-format", "text"])
        .output()
        .unwrap();
    assert_eq!(stream.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&stream.stderr),
        "Error: --input-format=stream-json requires output-format=stream-json.\n"
    );

    let provider = Command::new(env!("CARGO_BIN_EXE_codeness"))
        .args(["--provider", "bogus", "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(provider.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&provider.stderr),
        "Error: --provider must be anthropic, openai, openai-responses, gemini, bedrock, or vertex\n"
    );
}

#[test]
fn auto_mode_config_reads_project_local_settings_until_the_source_is_filtered() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    std::fs::write(
        dir.path().join(".claude/settings.local.json"),
        r#"{"autoMode":{"allow":["local layer rule"]}}"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .env("CLAUDE_CONFIG_DIR", dir.path().join("legacy-doge"))
            .args(args)
            .output()
            .unwrap()
    };

    // The default source set includes `local`, and auto-mode reads it as a
    // trusted rule source (`settings.ts:951-956`): a non-empty allow section
    // replaces the defaults entirely.
    let defaults = run(&["auto-mode", "config"]);
    assert!(
        defaults.status.success(),
        "{}",
        String::from_utf8_lossy(&defaults.stderr)
    );
    let rules: Value = serde_json::from_slice(&defaults.stdout).unwrap();
    assert_eq!(rules["allow"], json!(["local layer rule"]));

    // `--setting-sources user` drops the local layer before the command reads,
    // so the local rule disappears and the defaults come back.
    let filtered = run(&["--setting-sources", "user", "auto-mode", "config"]);
    assert!(
        filtered.status.success(),
        "{}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let rules: Value = serde_json::from_slice(&filtered.stdout).unwrap();
    assert_eq!(rules["allow"].as_array().unwrap().len(), 3);
    assert!(
        !rules["allow"]
            .as_array()
            .unwrap()
            .iter()
            .any(|rule| rule == "local layer rule"),
        "{rules}"
    );
}

#[test]
fn agents_command_respects_the_process_wide_setting_sources_flag() {
    let dir = tempfile::tempdir().unwrap();
    let agents = dir.path().join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("probe-reviewer.md"),
        "---\nname: probe-reviewer\ndescription: Source-filtering probe\nmodelTier: balance\n---\nReview",
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .env("CLAUDE_CONFIG_DIR", dir.path().join("legacy-doge"))
            .args(args)
            .output()
            .unwrap()
    };

    // The default source set (user, project, local) discovers the project
    // definition.
    let listed = run(&["agents"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(stdout.contains("Project agents:"), "stdout={stdout:?}");
    assert!(
        stdout.contains("probe-reviewer · balance tier"),
        "stdout={stdout:?}"
    );

    // The process-wide `--setting-sources user` selection drops the project
    // root, so the project agent is not listed at all.
    let filtered = run(&["--setting-sources", "user", "agents"]);
    assert!(
        filtered.status.success(),
        "{}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(!stdout.contains("probe-reviewer"), "stdout={stdout:?}");
    assert!(!stdout.contains("Project agents:"), "stdout={stdout:?}");
}

// ---------------------------------------------------------------------------
// `codeness auth <verb>` on the real binary
//
// Everything in this block asserts bytes on a NAMED STREAM plus an exit code,
// which is the part the in-process grammar tests in `rust/auth.rs` structurally
// cannot see: those call `parse_auth_args` directly, so they pass whether or not
// clap intercepts `--help` first and whether or not `command()` writes where
// legacy writes. The expected texts come from legacy's own output with the
// program token substituted for `codeness` — the one allowed byte delta.
// Golden sizes below pin the current renderer directly; historical size
// arithmetic is not used to excuse a listing that is merely similar.
// ---------------------------------------------------------------------------

/// Pin both credential stores and scrub child-only auth/diagnostic inputs.
/// Do not mutate the test process environment: other fixtures run in parallel.
fn auth_command(dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command
        .current_dir(dir)
        .env("CODENESS_CONFIG_DIR", dir.join("config"))
        .env("CLAUDE_CONFIG_DIR", dir.join("legacy-absent"));
    for name in [
        "NODE_ENV",
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "DOGE_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_OAUTH_SCOPES",
        "CLAUDE_CODE_OAUTH_CLIENT_ID",
        "CLAUDE_CODE_OAUTH_TOKEN_URL",
        "CLAUDE_CODE_OAUTH_API_BASE_URL",
        "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
        "CLAUDE_CODE_OAUTH_REDIRECT_URI",
        "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
        "CLAUDE_CODE_ACCOUNT_UUID",
        "CLAUDE_CODE_USER_EMAIL",
        "CLAUDE_CODE_ORGANIZATION_UUID",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
        "CLAUDE_CODE_SKIP_VERTEX_AUTH",
        "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
        "CODENESS_BASE_URL",
        "ANTHROPIC_BASE_URL",
        "BEDROCK_BASE_URL",
        "VERTEX_BASE_URL",
        "ANTHROPIC_VERTEX_PROJECT_ID",
        "ANTHROPIC_FOUNDRY_BASE_URL",
        "ANTHROPIC_FOUNDRY_RESOURCE",
        "ANTHROPIC_FOUNDRY_API_KEY",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "CLOUD_ML_REGION",
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "all_proxy",
        "ALL_PROXY",
        "NODE_EXTRA_CA_CERTS",
        "CLAUDE_CODE_CLIENT_CERT",
        "CLAUDE_CODE_CLIENT_KEY",
        "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
    ] {
        command.env_remove(name);
    }
    command
}

fn auth_run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    auth_command(dir).args(args).output().unwrap()
}

/// Assert that `args` wrote EXACTLY `text` to `expect_stream`, wrote nothing to
/// the other stream, and exited `rc`. All three at once, because the probe
/// corpus pins all three and the interesting failures are the ones where two of
/// the three still look right: `auth` with no verb prints the correct 332 bytes
/// and exits 1 but sends them to STDOUT, and a "no verb" arm that exits 0 is
/// invisible to a test that only compares text.
fn auth_assert(dir: &std::path::Path, args: &[&str], expect_stream: &str, rc: i32, text: &str) {
    let out = auth_run(dir, args);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let label = format!("auth {}", args.join(" "));
    assert_eq!(
        out.status.code(),
        Some(rc),
        "`codeness {label}` exited {:?}\nstdout={stdout:?}\nstderr={stderr:?}",
        out.status.code()
    );
    let (wanted, other, other_name) = match expect_stream {
        "stdout" => (&stdout, &stderr, "stderr"),
        "stderr" => (&stderr, &stdout, "stdout"),
        _ => panic!("expect_stream must be stdout or stderr"),
    };
    assert_eq!(
        wanted, text,
        "`codeness {label}` wrote the wrong bytes to {expect_stream}"
    );
    assert_eq!(
        wanted.len(),
        text.len(),
        "`codeness {label}` wrote {} bytes to {expect_stream}, expected {}",
        wanted.len(),
        text.len()
    );
    assert!(
        other.is_empty(),
        "`codeness {label}` also wrote to {other_name}: {other:?}"
    );
}

const AUTH_PARENT_HELP: &str = concat!(
    "Usage: codeness auth [options] [command]\n",
    "\n",
    "Manage authentication\n",
    "\n",
    "Options:\n",
    "  -h, --help        Display help for command\n",
    "\n",
    "Commands:\n",
    "  help [command]    display help for command\n",
    "  login [options]   Sign in to your Anthropic account\n",
    "  logout            Log out from your Anthropic account\n",
    "  status [options]  Show authentication status\n",
);

const AUTH_STATUS_HELP: &str = concat!(
    "Usage: codeness auth status [options]\n",
    "\n",
    "Show authentication status\n",
    "\n",
    "Options:\n",
    "  -h, --help  Display help for command\n",
    "  --json      Output as JSON (default)\n",
    "  --text      Output as human-readable text\n",
);

const AUTH_LOGIN_HELP: &str = concat!(
    "Usage: codeness auth login [options]\n",
    "\n",
    "Sign in to your Anthropic account\n",
    "\n",
    "Options:\n",
    "  --claudeai       Use Claude subscription (default)\n",
    "  --console        Use Anthropic Console (API usage billing) instead of Claude\n",
    "                   subscription\n",
    "  --email <email>  Pre-populate email address on the login page\n",
    "  -h, --help       Display help for command\n",
    "  --sso            Force SSO login flow\n",
);

const AUTH_LOGOUT_HELP: &str = concat!(
    "Usage: codeness auth logout [options]\n",
    "\n",
    "Log out from your Anthropic account\n",
    "\n",
    "Options:\n",
    "  -h, --help  Display help for command\n",
);

/// Exact current-program sizes, also pinned by rust/auth.rs's renderer tests.
/// The old recorded totals (338/204/400/130) differ by six, but that is not
/// the length of the literal `-legacy` suffix (seven). Assert the actual bytes
/// rather than deriving expectations from inconsistent historical arithmetic.
#[test]
fn auth_help_golden_sizes_match_the_current_program() {
    assert_eq!(AUTH_PARENT_HELP.len(), 332);
    assert_eq!(AUTH_STATUS_HELP.len(), 198);
    assert_eq!(AUTH_LOGIN_HELP.len(), 394);
    assert_eq!(AUTH_LOGOUT_HELP.len(), 124);
}

/// `--help`, `-h` and the `help` verb all reach the ported table instead of
/// clap. Delete `#[command(disable_help_flag = true)]` from `Command::Auth` and
/// the first two spellings fail here with clap's
/// `Usage: codeness auth [ARGS]...` — the in-process parser tests stay green
/// either way, which is exactly why this file exists.
#[test]
fn auth_help_flag_reaches_the_ported_verb_table() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["auth", "--help"],
        vec!["auth", "-h"],
        vec!["auth", "help"],
        vec!["auth", "--help", "badverb"],
        vec!["auth", "-h", "extra"],
        vec!["auth", "--help", "--", "status"],
        vec!["auth", "badverb", "--help"],
        vec!["auth", "log-out", "--help"],
        vec!["auth", "-x", "--help"],
        vec!["auth", "--help", "status"],
    ] {
        auth_assert(dir.path(), &args, "stdout", 0, AUTH_PARENT_HELP);
    }
}

/// The ONE listing legacy sends to STDERR with rc 1, reached three different
/// ways that must not be collapsed: no verb at all, a lone `--`, and
/// `help <not-a-verb>` (commander's `_dispatchSubcommand` guard). A port that
/// treats "nothing to run" as an ordinary help request prints identical bytes on
/// stdout with rc 0 and passes every other test in this file.
#[test]
fn auth_with_no_verb_prints_the_parent_help_on_stderr_and_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["auth"],
        vec!["auth", "--"],
        vec!["auth", "help", "badverb"],
        vec!["auth", "help", "--help"],
        vec!["auth", "help", "-h"],
        vec!["auth", "help", "help"],
        vec!["auth", "help", "help", "extra"],
        vec!["auth", "help", "badverb", "--help"],
    ] {
        auth_assert(dir.path(), &args, "stderr", 1, AUTH_PARENT_HELP);
    }
}

/// Each verb's block, byte-exact, on every spelling that produces it.
/// `login` is the one that can fail quietly: its `--console` description wraps,
/// and the continuation line's indent is derived from the WIDEST term in the
/// whole listing (15, from `--email <email>`) plus the two spacer columns plus
/// the two item-indent columns, so a renderer that pads per-section rather than
/// per-file puts `subscription` two characters early and still reads fine.
#[test]
fn auth_verb_help_bytes_match_legacy_on_every_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let want = |verb: &str| match verb {
        "status" => AUTH_STATUS_HELP,
        "login" => AUTH_LOGIN_HELP,
        "logout" => AUTH_LOGOUT_HELP,
        _ => unreachable!("test verbs"),
    };
    for verb in ["status", "login", "logout"] {
        auth_assert(
            dir.path(),
            &["auth", verb, "--help"],
            "stdout",
            0,
            want(verb),
        );
        auth_assert(dir.path(), &["auth", verb, "-h"], "stdout", 0, want(verb));
        auth_assert(dir.path(), &["auth", "help", verb], "stdout", 0, want(verb));
    }
    // A help flag anywhere in the tail wins over flags and unknown options alike.
    auth_assert(
        dir.path(),
        &["auth", "status", "--json", "--text", "--help"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "status", "--json", "--help"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "status", "--help", "--text"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "status", "--json", "-h", "extra"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "status", "extra", "-h"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "login", "--help", "--bogus"],
        "stdout",
        0,
        AUTH_LOGIN_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "login", "--bogus", "--help"],
        "stdout",
        0,
        AUTH_LOGIN_HELP,
    );
    // `help <verb> extra` still prints the verb's block: commander's help
    // command takes ONE argument, so `extra` is dropped by the rc-0 exit inside
    // `subCommand.help()` — but `help help extra` is not a verb, and that one
    // goes to stderr with rc 1 (asserted in the test above).
    auth_assert(
        dir.path(),
        &["auth", "help", "status", "extra"],
        "stdout",
        0,
        AUTH_STATUS_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "help", ""],
        "stdout",
        0,
        AUTH_PARENT_HELP,
    );
}

/// Error bytes, including commander's suggestion line — the half only a real
/// edit-distance port can produce. The `log-out` case is the canary for a
/// removed regression: Rust used to ALIAS `log-out` to `logout`, so the old code
/// logged the user out with rc 0 where legacy refuses with rc 1. If that alias
/// comes back this fails on the exit code before anything else can mask it.
#[test]
fn auth_error_bytes_match_legacy_including_suggestions() {
    let dir = tempfile::tempdir().unwrap();
    let cases: Vec<(Vec<&str>, &str)> = vec![
        // ---- unknown command, no close match ----
        (
            vec!["auth", "badverb"],
            "error: unknown command 'badverb'\n",
        ),
        (vec!["auth", "xqz"], "error: unknown command 'xqz'\n"),
        (vec!["auth", "zzz"], "error: unknown command 'zzz'\n"),
        (vec!["auth", "st"], "error: unknown command 'st'\n"),
        (vec!["auth", "lst"], "error: unknown command 'lst'\n"),
        (vec!["auth", "LOGOUT"], "error: unknown command 'LOGOUT'\n"),
        (vec!["auth", "STATUS"], "error: unknown command 'STATUS'\n"),
        (
            vec!["auth", "helpstat"],
            "error: unknown command 'helpstat'\n",
        ),
        (vec!["auth", ""], "error: unknown command ''\n"),
        (
            vec!["auth", "badverb", "--bogus"],
            "error: unknown command 'badverb'\n",
        ),
        // ---- unknown command, WITH suggestion ----
        (
            vec!["auth", "log-out"],
            "error: unknown command 'log-out'\n(Did you mean logout?)\n",
        ),
        (
            vec!["auth", "log-out", "extra"],
            "error: unknown command 'log-out'\n(Did you mean logout?)\n",
        ),
        (
            vec!["auth", "logou"],
            "error: unknown command 'logou'\n(Did you mean logout?)\n",
        ),
        (
            vec!["auth", "stat2"],
            "error: unknown command 'stat2'\n(Did you mean status?)\n",
        ),
        (
            vec!["auth", "stat"],
            "error: unknown command 'stat'\n(Did you mean status?)\n",
        ),
        (
            vec!["auth", "log"],
            "error: unknown command 'log'\n(Did you mean login?)\n",
        ),
        (
            vec!["auth", "logi"],
            "error: unknown command 'logi'\n(Did you mean login?)\n",
        ),
        (
            vec!["auth", "hel"],
            "error: unknown command 'hel'\n(Did you mean help?)\n",
        ),
        (
            vec!["auth", "hepl"],
            "error: unknown command 'hepl'\n(Did you mean help?)\n",
        ),
        (
            vec!["auth", "helpp"],
            "error: unknown command 'helpp'\n(Did you mean help?)\n",
        ),
        (
            vec!["auth", "out"],
            "error: unknown command 'out'\n(Did you mean logout?)\n",
        ),
        (
            vec!["auth", "login-"],
            "error: unknown command 'login-'\n(Did you mean login?)\n",
        ),
        // ---- unknown option at the parent level (`auth` declares none, so
        //      only `--help` is near enough to be offered) ----
        (
            vec!["auth", "--bogus", "badverb"],
            "error: unknown option '--bogus'\n",
        ),
        (vec!["auth", "--te"], "error: unknown option '--te'\n"),
        (
            vec!["auth", "--status"],
            "error: unknown option '--status'\n",
        ),
        (vec!["auth", "--login"], "error: unknown option '--login'\n"),
        (
            vec!["auth", "--json", "status"],
            "error: unknown option '--json'\n",
        ),
        (
            vec!["auth", "--hepl"],
            "error: unknown option '--hepl'\n(Did you mean --help?)\n",
        ),
        (
            vec!["auth", "--hlep"],
            "error: unknown option '--hlep'\n(Did you mean --help?)\n",
        ),
        // ---- unknown option under `status` ----
        (
            vec!["auth", "status", "--te"],
            "error: unknown option '--te'\n(Did you mean --text?)\n",
        ),
        (
            vec!["auth", "status", "--jso"],
            "error: unknown option '--jso'\n(Did you mean --json?)\n",
        ),
        (
            vec!["auth", "status", "--jsonn"],
            "error: unknown option '--jsonn'\n(Did you mean --json?)\n",
        ),
        (
            vec!["auth", "status", "--sso"],
            "error: unknown option '--sso'\n(Did you mean --json?)\n",
        ),
        (
            vec!["auth", "status", "--console"],
            "error: unknown option '--console'\n",
        ),
        (
            vec!["auth", "status", "--h"],
            "error: unknown option '--h'\n",
        ),
        (
            vec!["auth", "status", "--text=x"],
            "error: unknown option '--text=x'\n(Did you mean --text?)\n",
        ),
        // ---- unknown option under `login` ----
        (
            vec!["auth", "login", "--json"],
            "error: unknown option '--json'\n(Did you mean --sso?)\n",
        ),
        (
            vec!["auth", "login", "--emai"],
            "error: unknown option '--emai'\n(Did you mean --email?)\n",
        ),
        (
            vec!["auth", "login", "--consol"],
            "error: unknown option '--consol'\n(Did you mean --console?)\n",
        ),
        // The whole token is reported, `=value` included, because commander only
        // splits `=` for an option that accepts a value — yet the suggestion
        // still resolves to `--console`.
        (
            vec!["auth", "login", "--console=x"],
            "error: unknown option '--console=x'\n(Did you mean --console?)\n",
        ),
        (
            vec!["auth", "login", "--bogus"],
            "error: unknown option '--bogus'\n",
        ),
        // The FIRST bad token is the one named, whichever way the tail runs.
        (
            vec!["auth", "login", "--bogus", "--email", "x"],
            "error: unknown option '--bogus'\n",
        ),
        (
            vec!["auth", "login", "--email", "x", "--bogus"],
            "error: unknown option '--bogus'\n",
        ),
        (
            vec!["auth", "logout", "extra", "--bogus"],
            "error: unknown option '--bogus'\n",
        ),
        // ---- flags this CLI invented and legacy never had ----
        // The fork's three hidden login flags (`--manual`, `--authorization-code`,
        // `--refresh-token`) are deliberately NOT listed as refusals here: legacy
        // never declared them, so there are no legacy bytes to compare, and an
        // earlier version of this table asserted the strict port's refusal of them
        // — the regression `AUTH_HIDDEN_LOGIN_FLAGS` fixes. Parse acceptance is
        // covered in-process (`rust/auth.rs` parse table yields `Invoke(login)` for
        // all three) and end-to-end by
        // `auth_login_manual_flag_reaches_the_action` below. `--refresh-token X`
        // gets no CLI-level assertion at all: `auth_run` has no provider
        // containment and that action would POST the token to a real endpoint.
        // Legacy measures for the flags it DOES declare stay above and below.
        // ---- missing value, quoting the full spec ----
        (
            vec!["auth", "login", "--email"],
            "error: option '--email <email>' argument missing\n",
        ),
        // `-h` FIRST, so the scan reaches `--email` last and the missing value
        // outranks the help flag.
        (
            vec!["auth", "login", "-h", "--email"],
            "error: option '--email <email>' argument missing\n",
        ),
        // ---- excess arguments, with and without the separator ----
        (
            vec!["auth", "status", "--text", "extra"],
            "error: too many arguments for 'status'. Expected 0 arguments but got 1.\n",
        ),
        (
            vec!["auth", "status", "--", "extra"],
            "error: too many arguments for 'status'. Expected 0 arguments but got 1.\n",
        ),
    ];
    for (args, text) in cases {
        auth_assert(dir.path(), &args, "stderr", 1, text);
    }
}

/// The suggestion engine is reachable through the binary, and the short-word
/// rows are the ones a shortcut implementation cannot fake. `--h` gets NO
/// suggestion because `h`→`help` is distance 3 over length 4, so similarity
/// 0.25 fails the `> 0.4` gate; a port that offered the closest candidate
/// regardless would answer `(Did you mean --help?)` for all four rows below and
/// every SUGGEST row in the file above would still pass.
#[test]
fn auth_suggestions_refuse_words_too_far_from_every_candidate() {
    let dir = tempfile::tempdir().unwrap();
    auth_assert(
        dir.path(),
        &["auth", "status", "--h"],
        "stderr",
        1,
        "error: unknown option '--h'\n",
    );
    auth_assert(
        dir.path(),
        &["auth", "logout", "--jso"],
        "stderr",
        1,
        "error: unknown option '--jso'\n",
    );
    auth_assert(
        dir.path(),
        &["auth", "logout", "--json"],
        "stderr",
        1,
        "error: unknown option '--json'\n",
    );
    auth_assert(
        dir.path(),
        &["auth", "st"],
        "stderr",
        1,
        "error: unknown command 'st'\n",
    );
}

/// The actions still run, which is the part of the contract this port must NOT
/// disturb: `status` prints JSON by default and switches on `--text`, and the
/// verb flags survive the parser intact. The three argv shapes that reach
/// `login`'s action (`--email -h`, `--email --help`, `--email=x`) are asserted
/// in-process only, because on this machine the action's own first step is the
/// Windows git-bash check and legacy recorded that runtime 232-byte warning, not
/// a parse result.
#[test]
fn auth_actions_still_receive_their_flags() {
    let dir = tempfile::tempdir().unwrap();

    let json = auth_run(dir.path(), &["auth", "status"]);
    assert!(
        json.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&json.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap_or_else(|error| {
        panic!(
            "`auth status` must print JSON on stdout: {error}\nstdout={}",
            String::from_utf8_lossy(&json.stdout)
        )
    });
    assert!(
        parsed.get("loggedIn").is_some(),
        "status JSON lost a field: {parsed:?}"
    );

    let text = auth_run(dir.path(), &["auth", "status", "--text"]);
    assert!(
        text.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&text.stderr)
    );
    let body = String::from_utf8_lossy(&text.stdout).into_owned();
    assert_eq!(
        body, "Not logged in. Run 'codeness auth login' to authenticate.\n",
        "`auth status --text` must print the current human form, not JSON"
    );
    assert!(text.stderr.is_empty());

    // `logout` in a scratch config dir has nothing to remove and says so.
    let logout = auth_run(dir.path(), &["auth", "logout"]);
    assert!(
        logout.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&logout.stderr)
    );
    let body = String::from_utf8_lossy(&logout.stdout).into_owned();
    assert!(
        body.contains("credentials") || body.contains("Removed"),
        "`auth logout` output changed: {body:?}"
    );
}

/// An unrecognised VERB must not be mistaken for an unrecognised OPTION, and
/// neither may be swallowed by clap's `trailing_var_arg` positional. That last
/// clause is not hypothetical: this CLI has already had a permission control
/// invalidated by an argv shape, so the flags-after-verb path is asserted here
/// rather than trusted.
#[test]
fn auth_flags_after_the_verb_still_reach_the_grammar() {
    let dir = tempfile::tempdir().unwrap();
    auth_assert(
        dir.path(),
        &["auth", "status", "--te"],
        "stderr",
        1,
        "error: unknown option '--te'\n(Did you mean --text?)\n",
    );
    auth_assert(
        dir.path(),
        &["auth", "badverb", "--help"],
        "stdout",
        0,
        AUTH_PARENT_HELP,
    );
    auth_assert(
        dir.path(),
        &["auth", "help", "badverb"],
        "stderr",
        1,
        AUTH_PARENT_HELP,
    );
}

/// The fork-only hidden flags are PARSED, not refused: `auth login --manual`
/// gets past the grammar into the action, whose browser-flow prompt appears on
/// stdout. (A test that ran `--manual` and then asserted the action's own
/// terminal guard proved nothing — under cargo test stdin is not a terminal, so
/// the guard fired at a code path the real flag never reaches; the URL below is
/// what `--manual` actually prints. Proving PARSE also means proving absence: a
/// grammar that printed BOTH would still contain the string.)
///
/// Safe to execute: the manual flow prints its prompt and then blocks on
/// paste/loopback, so no request leaves the process — unlike `--refresh-token`,
/// which would POST to the token endpoint and is left to the in-process parse
/// table.
#[test]
fn auth_login_manual_flag_reaches_the_action() {
    let dir = tempfile::tempdir().unwrap();
    let out = auth_run(dir.path(), &["auth", "login", "--manual"]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stdout.contains("oauth/authorize"),
        "`--manual` must reach the action that prints the authorization URL;          stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        !stderr.starts_with("error: unknown option"),
        "`--manual` was refused by the grammar again: {stderr:?}"
    );
    assert!(
        !stderr.contains("error:"),
        "the grammar must emit no usage error for a declared (hidden) option:          {stderr:?}"
    );
}

/// A hidden option must not surface as a `suggestSimilar` CANDIDATE either.
///
/// This is the assertion that caught a live defect during development: dropping
/// only the candidate filter (leaving the listing filter intact) still passes
/// every help-bytes and parse test, while `auth login --manu` answers
/// `(Did you mean --manual?)` — telling a user about a flag the help text
/// deliberately hides. Legacy offers no such suggestion because it declares no
/// such option; the closest it can name is `--console`-style visible surface.
#[test]
fn hidden_login_flags_are_not_suggested() {
    let dir = tempfile::tempdir().unwrap();
    let out = auth_run(dir.path(), &["auth", "login", "--manu"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        stderr,
        "error: unknown option '--manu'
",
        "a near-miss of a HIDDEN flag must get no suggestion: {stderr:?}"
    );
    let out2 = auth_run(dir.path(), &["auth", "login", "--author"]);
    let stderr2 = String::from_utf8_lossy(&out2.stderr).into_owned();
    assert!(
        !stderr2.contains("authorization-code"),
        "`--author` must not be steered at a hidden flag: {stderr2:?}"
    );
}

/// `codeness skills` is a Rust extension with no legacy counterpart (legacy
/// treats the bare word as a PROMPT), so its help is rendered by
/// `commands::skills_command` rather than by clap. Measured before the fix:
/// `--help` and `-h` printed clap's generic `Usage: codeness.exe skills
/// [ARGS]...` while only the non-flag `help` spelling reached the real text —
/// the same one-attribute trap `mcp`, `auth` and `plugin` each hit.
#[test]
fn skills_help_describes_the_extension_on_every_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .env_remove("NODE_ENV")
            .args(args)
            .output()
            .expect("the codeness binary runs")
    };
    let mut texts: Vec<String> = Vec::new();
    for spelling in ["--help", "-h", "help"] {
        let out = run(&["skills", spelling]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "`skills {spelling}` must exit 0"
        );
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            stdout.starts_with(
                "Usage: codeness skills
"
            ),
            "`skills {spelling}` printed: {stdout:?}"
        );
        assert!(
            !stdout.contains("[ARGS]"),
            "clap intercepted the help flag for `{spelling}`: {stdout:?}"
        );
        // The help must say what the command does AND that it is an extension,
        // or it advertises a surface legacy never had as if parity required it.
        assert!(
            stdout.contains("Rust extension") && stdout.contains("no `skills` subcommand"),
            "help must disclose the divergence: {stdout:?}"
        );
        texts.push(stdout);
    }
    assert_eq!(texts[0], texts[1], "--help and -h must agree");
    assert_eq!(texts[1], texts[2], "`help` and --help must agree");

    // Bare `skills` still renders the panel — the extension's actual purpose —
    // and unexpected arguments still fail rather than silently printing help.
    let bare = run(&["skills"]);
    assert_eq!(bare.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&bare.stdout).contains("Skills ("),
        "bare `skills` must keep the panel"
    );
    let extra = run(&["skills", "extra"]);
    assert_eq!(
        extra.status.code(),
        Some(1),
        "unexpected args must still fail"
    );
    assert!(extra.stdout.is_empty(), "failure must not print the panel");
}

/// The split between legacy flags this CLI has really ported and the last one
/// that was parked. `--sdk-url` graduated in round 143: the ported half in
/// this test still pins each argv form against the flag's own consumer clause,
/// and the former refused half now pins that the flag reaches the credential
/// gate instead of the parser.
///
/// What this test deliberately does NOT claim: that the transport half is
/// covered here. The live WebSocket loop is `tests/sdk_url_fixture.rs`, which
/// runs the real binary against a loopback SDK socket; the decision half is
/// pinned in-process by `print_io::tests`.
///
/// `--max-budget-usd` WAS one of the nine and its row is now gone, because its
/// consumer landed: the flag parses with legacy's `Number()` validation
/// (`cli_args.rs`) AND the turn loop enforces it as
/// `FailureKind::MaxBudgetUsd` (`main.rs::max_budget_usd_failure`). Both halves
/// are pinned by `tests/max_budget_fixture.rs`, which is the "only when" this
/// comment asked for — dropping the row without that fixture would recreate the
/// silent accept-and-ignore this list exists to catch. It stays here as the
/// positive control so the rejected assertions cannot pass vacuously.
///
/// `--prefill` has also graduated (lane r92-prefill): `cli_args.rs` declares it,
/// `main.rs` forwards it to `tty::run_with_plugins_and_models`, and `run_tui`
/// seeds the editor through `tty::prefill_input` before the first paint. Its
/// seeding half is pinned by `tty::prefill_tests` (legacy's truthiness gate +
/// trim, caret position, empty/no-flag cases); the parse half is asserted below
/// in `prefill_flag_parses_and_reaches_its_own_declaration`.
///
/// `--file` graduated in the r92-files wave: `cli_args.rs` declares it and
/// `main.rs` calls `files_api::plan_file_download` before either output mode
/// runs, so a run without the session token fails at the consumer's own
/// message rather than at the parser.
///
/// `--task-budget` graduated in the same wave: `cli_args.rs` declares it with
/// legacy's `Number()` + positive-integer parser and `main.rs` threads it into
/// `RichOptions.task_budget`, so an invalid value fails at that parser clause.
///
/// `--fallback-model` graduated in lane r92-fallback-model: `cli_args.rs`
/// declares it, `main.rs` refuses an identical fallback with legacy's
/// `src/main.tsx:1342-1346` sentence before credentials, and the registry
/// carries it to the turn loop, which switches the model when the transport
/// reports the counted third 529 (`src/query.ts:894-946`). Its refusal row is
/// in the ported table above rather than the rejected list.
/// `--permission-prompt-tool` left the rejected list in round 99, when its real
/// consumer landed (`tool_loop::dispatch_call_with_permission_prompt`) together
/// with its parser declaration. The rule that governs that list is exactly this:
/// delete the tuple in the commit where the consumer lands — not before, and not
/// by relaxing the assertions.
///
/// This proves the half it can prove offline. The flag must now PARSE (no
/// "unexpected argument") and the run must still exit 1. It does not reach the
/// flag's own resolution clause here because this fixture sets no credential, so
/// the process stops at auth first; that the resolution error itself is produced
/// is covered by `permission_prompt::` and `tool_loop::` unit tests, which drive
/// a live McpRegistry.
#[test]
fn permission_prompt_tool_is_parsed_after_its_consumer_landed() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .env("CODENESS_BASE_URL", "http://127.0.0.1:9")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env_remove("NODE_ENV")
            .env_remove("CODENESS_API_KEY")
            .args(args)
            .output()
            .expect("the codeness binary runs")
    };
    for args in [
        ["--permission-prompt-tool", "nosuchtool", "-p", "hi"],
        ["-p", "hi", "--permission-prompt-tool", "nosuchtool"],
    ] {
        let output = run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            !stderr.contains("unexpected argument"),
            "`{args:?}` must be parsed now that its consumer exists: {stderr:?}"
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "`{args:?}` still exits 1 (no credential), stderr={stderr:?}"
        );
    }
}

#[test]
fn four_unported_legacy_flags_fail_in_the_parser_not_silently() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            // Containment, not behaviour: if a regression makes one of these
            // flags parse, the run must not reach a real provider. A dead
            // loopback port turns that accident into a local failure.
            .env("CODENESS_BASE_URL", "http://127.0.0.1:9")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env_remove("NODE_ENV")
            .args(args)
            .output()
            .expect("the codeness binary runs")
    };

    // PORTED half of the split. A row must name (flag, a value its legacy
    // argParser rejects, the clause that parser writes) — proving the binary
    // parses the flag and reaches the flag's own value parser rather than an
    // "unexpected argument" arm. Real enforcement for `--max-budget-usd` is
    // `tests/max_budget_fixture.rs`; this row is the parse half only.
    let ported: &[(&str, &str, &str)] = &[
        (
            "--max-budget-usd",
            "0",
            "--max-budget-usd must be a positive number greater than 0",
        ),
        // `--file` has no parser-level rejection clause; its consumer's own
        // refusal is the proof the flag reached real code
        // (`files_api.rs::SESSION_TOKEN_REQUIRED_MESSAGE`, `main.tsx:1318`).
        (
            "--file",
            "a:b",
            "Error: Session token required for file downloads. \
             CLAUDE_CODE_SESSION_ACCESS_TOKEN must be set.",
        ),
        // `--task-budget` fails at its own argParser clause, exactly legacy's
        // `Number()` + positive-integer rule (`src/main.tsx:989-993`).
        (
            "--task-budget",
            "1.5",
            "--task-budget must be a positive integer",
        ),
        // `--fallback-model` has no parser-level rejection clause either; its
        // consumer (`main.rs`'s `src/main.tsx:1342-1346` early refusal) is the
        // proof the flag reached real code. Legacy compares only against an
        // explicitly set `--model`, so the loop above adds `--model m` for this
        // row and the refusal clause fires.
        (
            "--fallback-model",
            "m",
            "Error: Fallback model cannot be the same as the main model. \
             Please specify a different model for --fallback-model.",
        ),
    ];
    for (flag, value, clause) in ported {
        // Legacy refuses `--fallback-model` only against an explicitly set
        // `--model` (`src/main.tsx:1343`: `fallbackModel === options.model`),
        // so the fallback row must name the main model for the clause to fire.
        let with_main_model = *flag == "--fallback-model";
        for args in [
            if with_main_model {
                vec!["--model", *value, *flag, *value, "-p", "hi"]
            } else {
                vec![*flag, *value, "-p", "hi"]
            },
            if with_main_model {
                vec!["-p", "hi", "--model", *value, *flag, *value]
            } else {
                vec!["-p", "hi", *flag, *value]
            },
        ] {
            let output = run(&args);
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert_eq!(
                output.status.code(),
                Some(1),
                "`{args:?}` must exit 1, stderr={stderr:?}"
            );
            assert!(
                output.stdout.is_empty(),
                "`{args:?}` must print nothing on stdout, got {:?}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                !stderr.contains("unexpected argument"),
                "`{args:?}` was rejected by the parser, so `{flag}` is not ported after all: {stderr:?}"
            );
            assert!(
                stderr.contains(clause),
                "`{args:?}` did not reach the flag's own argParser clause: {stderr:?}"
            );
        }
    }

    // `--sdk-url` GRADUATED in round 143. It is declared (hidden, like
    // legacy's `.hideHelp()`) and its consumer runs, so the old expectation
    // — a named parser park — is gone by design. What must survive is the
    // negative half: the flag can never fall back to clap's anonymous
    // `unexpected argument` line, and it must not be re-parked. With no
    // credential in this harness the run stops at the credential gate, which
    // proves the parser accepted the flag and the binary moved past it.
    for args in [
        vec!["--sdk-url", "http://x", "-p", "hi"],
        vec!["-p", "hi", "--sdk-url", "http://x"],
    ] {
        let output = run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(
            output.status.code(),
            Some(1),
            "`{args:?}` must exit 1, stderr={stderr:?}"
        );
        assert!(
            output.stdout.is_empty(),
            "`{args:?}` must print nothing on stdout, got {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            !stderr.contains("unexpected argument"),
            "`{args:?}` fell back to clap's generic refusal: {stderr:?}"
        );
        assert!(
            !stderr.contains("is parked"),
            "`{args:?}` is still refused by a stale park: {stderr:?}"
        );
        assert!(
            stderr.contains("API_KEY"),
            "`{args:?}` did not reach the credential gate, so the flag never parsed: {stderr:?}"
        );
    }
}

/// `--sdk-url` is legacy-hidden (`src/main.tsx:3867` `.hideHelp()`), and
/// commander's lazy parse lets a later `--help` win over it. `main.rs` keeps
/// that order by asking `help_request_prefix` before any flag handling, so an
/// invalid or missing endpoint cannot steal a help request.
#[test]
fn sdk_url_stays_hidden_and_help_still_wins_over_the_park() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            .env("CODENESS_BASE_URL", "http://127.0.0.1:9")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env_remove("NODE_ENV")
            .args(args)
            .output()
            .expect("the codeness binary runs")
    };

    let help = run(&["--help"]);
    assert_eq!(help.status.code(), Some(0), "`--help` must exit 0");
    let stdout = String::from_utf8_lossy(&help.stdout).into_owned();
    assert!(stdout.contains("Usage:"), "`--help` lost its usage block");
    // `.hideHelp()` hides the OPTION ROW, not every mention of the spelling:
    // this port renders `--agent`'s long doc comment into the same page, and
    // that prose names the parked flag. A declared option row starts at the
    // left margin with the flag; a wrapped sentence does not.
    assert!(
        !stdout
            .lines()
            .any(|line| line.trim_start().starts_with("--sdk-url")),
        "legacy hides the `--sdk-url` option row with `.hideHelp()` \
         (`src/main.tsx:3867`); the word may still appear in `--agent`'s help prose"
    );

    // Commander's deferred `_outputHelpIfRequested` runs before the unknown-
    // option refusal, so `--sdk-url ... --help` prints help at rc 0.
    let lazy = run(&["--sdk-url", "http://x", "--help"]);
    assert_eq!(
        lazy.status.code(),
        Some(0),
        "`--sdk-url ... --help` must still print help, stderr={:?}",
        String::from_utf8_lossy(&lazy.stderr)
    );
    assert!(
        String::from_utf8_lossy(&lazy.stdout).contains("Usage:"),
        "`--sdk-url ... --help` did not print the help page"
    );
}

/// `--prefill`'s parse half at the binary boundary. `--help` makes clap render
/// help and exit 0 *after* parsing, so this proves both argv orders are accepted
/// without starting a session, opening a terminal, or contacting a provider.
/// The consumer half (what the editor is seeded with) is pinned by
/// `tty::prefill_tests`; a real TUI is deliberately never launched here.
#[test]
fn prefill_flag_parses_and_reaches_its_own_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_codeness"))
            .current_dir(dir.path())
            .env("CODENESS_CONFIG_DIR", dir.path().join("config"))
            // Same containment as the guard test: a parse regression must not
            // reach a real provider even if the run gets further than expected.
            .env("CODENESS_BASE_URL", "http://127.0.0.1:9")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .env_remove("NODE_ENV")
            .args(args)
            .output()
            .expect("the codeness binary runs")
    };

    for args in [
        vec!["--prefill", "draft", "--help"],
        vec!["-p", "hi", "--prefill", "draft", "--help"],
        // The value survives an empty spelling too (legacy's truthiness gate is
        // the consumer's job, not the parser's).
        vec!["--prefill", "", "--help"],
    ] {
        let output = run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(
            output.status.code(),
            Some(0),
            "`{args:?}` must parse and render help, stderr={stderr:?}"
        );
        assert!(
            stdout.contains("Usage:"),
            "`{args:?}` did not render clap's help: {stdout:?}"
        );
        // The parser's rejection goes to stderr; the help body itself quotes the
        // phrase "unexpected argument" in existing parity notes, so only stderr
        // is a valid negative signal here.
        assert!(
            !stderr.contains("unexpected argument"),
            "`{args:?}` was still rejected at the parser: {stderr:?}"
        );
    }

    // Arity is unchanged: a missing value is a parse error, not an empty seed.
    let missing = run(&["--prefill"]);
    let stderr = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert_eq!(
        missing.status.code(),
        Some(1),
        "`--prefill` without a value must exit 1: {stderr:?}"
    );
    assert_eq!(
        stderr, "error: option '--prefill <text>' argument missing\n",
        "`--prefill` without a value must retain the Commander diagnostic"
    );
    assert!(missing.stdout.is_empty());
    assert!(
        !stderr.contains("unexpected argument"),
        "`--prefill` is declared, so a missing value must not read as an unknown flag: {stderr:?}"
    );
}
