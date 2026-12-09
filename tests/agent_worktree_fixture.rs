//! Public CLI -> `Agent` with `isolation: "worktree"` -> child cwd -> parent.
//!
//! Legacy's measured path (`AgentTool.tsx:583-690`, `utils/worktree.ts:902-1178`):
//! the worktree is created from the repository head, the child runs with that
//! directory as its cwd, a dirty/ahead tree is kept and reported as
//! `worktreePath`/`worktreeBranch`, and a clean tree is removed again.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn provider(replies: Vec<Value>) -> (String, mpsc::Receiver<Vec<Value>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut socket: TcpStream = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("provider accept: {error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut data = Vec::new();
            let mut buffer = [0; 4096];
            let end = loop {
                let count = socket.read(&mut buffer).unwrap();
                assert!(count > 0);
                data.extend_from_slice(&buffer[..count]);
                if let Some(index) = data.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&data[..end]).to_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            while data.len() < end + length {
                let count = socket.read(&mut buffer).unwrap();
                assert!(count > 0);
                data.extend_from_slice(&buffer[..count]);
            }
            let request: Value = serde_json::from_slice(&data[end..end + length]).unwrap();
            let streams = request["stream"] == true;
            requests.push(request);
            let (body, kind) = if streams {
                let mut events = vec![json!({"type":"message_start","message":{
                    "id":"agent-worktree-fixture","role":"assistant","content":[],
                    "usage":{"input_tokens":1,"output_tokens":0}
                }})];
                for (index, block) in reply["content"].as_array().unwrap().iter().enumerate() {
                    let mut start = block.clone();
                    if block["type"] == "tool_use" {
                        start["input"] = json!({});
                    }
                    if block["type"] == "text" {
                        start["text"] = json!("");
                    }
                    events.push(
                        json!({"type":"content_block_start","index":index,"content_block":start}),
                    );
                    if block["type"] == "tool_use" {
                        events.push(json!({"type":"content_block_delta","index":index,"delta":{
                            "type":"input_json_delta","partial_json":block["input"].to_string()
                        }}));
                    }
                    if block["type"] == "text" {
                        events.push(json!({"type":"content_block_delta","index":index,"delta":{
                            "type":"text_delta","text":block["text"]
                        }}));
                    }
                    events.push(json!({"type":"content_block_stop","index":index}));
                }
                events.push(json!({"type":"message_delta","delta":{"stop_reason":reply["stop_reason"]},"usage":{"output_tokens":1}}));
                events.push(json!({"type":"message_stop"}));
                (
                    events
                        .iter()
                        .map(|event| format!("data: {event}\n\n"))
                        .collect::<String>(),
                    "text/event-stream",
                )
            } else {
                (reply.to_string(), "application/json")
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        tx.send(requests).unwrap();
    });
    (url, rx, handle)
}

fn tool(id: &str, name: &str, input: Value) -> Value {
    json!({"content":[{"type":"tool_use","id":id,"name":name,"input":input}],"stop_reason":"tool_use"})
}

fn done() -> Value {
    json!({"content":[{"type":"text","text":"done"}],"stop_reason":"end_turn"})
}

fn cli(dir: &Path, url: &str) -> Output {
    cli_with_options(dir, url, &[], &[])
}

fn cli_with_options(dir: &Path, url: &str, flags: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    command.env_clear();
    for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .current_dir(dir)
        .env("CODENESS_CONFIG_DIR", dir.join("config"))
        .env("CLAUDE_CONFIG_DIR", dir.join("doge"))
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("LOCALAPPDATA", dir.join("home"))
        .env("APPDATA", dir.join("home"))
        .env("CODENESS_API_KEY", "fixture")
        .env("ENABLE_TOOL_SEARCH", "false")
        .env("API_TIMEOUT_MS", "10000")
        .args(["--system-prompt", "Agent worktree fixture system prompt"])
        .args([
            "--api-format",
            "anthropic",
            "--base-url",
            url,
            "--model",
            "claude-sonnet-4-6",
        ])
        .args([
            "-p",
            "go",
            "--session-id",
            "a9c1e2f3-4b5c-4d6e-8f70-112233445566",
            "--tools",
            "Agent,Read,Write",
            "--allowed-tools",
            "Agent,Read,Write",
        ])
        .args(flags)
        .envs(extra_env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "agent worktree CLI timed out; stderr={}\nstdout={}",
                String::from_utf8_lossy(&output.stderr),
                String::from_utf8_lossy(&output.stdout)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn result(request: &Value, id: &str) -> String {
    let block = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("missing result {id}: {request}"));
    assert_ne!(block["is_error"], true, "result {id}: {block}");
    // A tool result may be carried as a plain string or as an array of text
    // blocks (the executor's `content_blocks` handoff). The worktree report is
    // what this fixture checks, so flatten both shapes to text.
    match &block["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected tool result content for {id}: {other}"),
    }
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap()
}

/// The worktree keeps a child's edits out of the parent tree, and the parent's
/// uncommitted changes stay out of the child's copy; a clean run is removed.
#[test]
fn worktree_isolation_separates_the_child_and_cleans_up_when_clean() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.email", "fixture@example.com"]);
    git(&repo, &["config", "user.name", "Fixture"]);
    std::fs::write(repo.join("x"), "committed-marker").unwrap();
    git(&repo, &["add", "x"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    // Uncommitted parent state: the worktree branches from HEAD, so it must
    // *not* see this, unlike the explicit-cwd child which shares the tree.
    std::fs::write(repo.join("x"), "parent-dirty-marker").unwrap();
    let child_dir = dir.path().join("other-cwd");
    std::fs::create_dir(&child_dir).unwrap();
    std::fs::write(child_dir.join("x"), "explicit-cwd-marker").unwrap();

    let (url, rx, handle) = provider(vec![
        tool(
            "isolated",
            "Agent",
            json!({
                "description": "isolated child",
                "prompt": "read x then write y",
                "subagent_type": "general-purpose",
                "isolation": "worktree"
            }),
        ),
        tool("child-read", "Read", json!({"file_path": "x"})),
        tool(
            "child-write",
            "Write",
            json!({"file_path": "y", "content": "child-change"}),
        ),
        done(),
        tool("parent-read", "Read", json!({"file_path": "x"})),
        tool(
            "cwd-child",
            "Agent",
            json!({
                "description": "cwd child",
                "prompt": "read x",
                "subagent_type": "general-purpose",
                "cwd": child_dir
            }),
        ),
        tool("cwd-read", "Read", json!({"file_path": "x"})),
        done(),
        tool(
            "clean-child",
            "Agent",
            json!({
                "description": "clean child",
                "prompt": "read only",
                "subagent_type": "general-purpose",
                "isolation": "worktree"
            }),
        ),
        tool("clean-read", "Read", json!({"file_path": "x"})),
        done(),
        done(),
    ]);
    let output = cli(&repo, &url);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    handle.join().unwrap();
    assert_eq!(requests.len(), 12);

    // The isolated child ran in the worktree: its Read saw the committed file,
    // not the parent's uncommitted edit.
    let isolated = result(&requests[4], "isolated");
    let child_read = result(&requests[2], "child-read");
    assert!(child_read.contains("committed-marker"), "{child_read}");
    assert!(!child_read.contains("parent-dirty-marker"), "{child_read}");
    assert!(isolated.contains("worktreePath:"), "{isolated}");
    assert!(
        isolated.contains("worktreeBranch: worktree-agent-a"),
        "{isolated}"
    );
    let worktree_line = isolated
        .lines()
        .find(|line| line.starts_with("worktreePath: "))
        .expect("worktreePath line");
    let worktree = canonical(Path::new(
        worktree_line.trim_start_matches("worktreePath: "),
    ));
    let root = canonical(&repo);
    assert!(
        worktree.starts_with(root.join(".claude").join("worktrees")),
        "{}",
        worktree.display()
    );
    // The child wrote inside the worktree only.
    assert_eq!(
        std::fs::read_to_string(worktree.join("y")).unwrap(),
        "child-change"
    );
    assert!(!repo.join("y").exists());

    // The parent's dirty copy was never touched, and an explicit `cwd` child
    // sees that other tree rather than the worktree or the repo.
    let parent_read = result(&requests[5], "parent-read");
    assert!(parent_read.contains("parent-dirty-marker"), "{parent_read}");
    let cwd_read = result(&requests[7], "cwd-read");
    assert!(cwd_read.contains("explicit-cwd-marker"), "{cwd_read}");

    // The clean child's worktree was removed, and its result reports no path.
    let clean = result(&requests[11], "clean-child");
    assert!(!clean.contains("worktreePath:"), "{clean}");
    let worktrees = root.join(".claude").join("worktrees");
    let remaining: Vec<PathBuf> = std::fs::read_dir(&worktrees)
        .unwrap()
        .map(|entry| canonical(&entry.unwrap().path()))
        .collect();
    assert_eq!(
        remaining,
        vec![worktree.clone()],
        "only the dirty worktree stays"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "done");
}

// Eager instruction context is present before the child's first tool result.
fn round05_write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn round05_initial_files(project: &Path) {
    for (relative, text) in [
        ("managed/CLAUDE.md", "R05_MANAGED"),
        ("home/.claude/CLAUDE.md", "R05_UPSTREAM_USER"),
        ("doge/CLAUDE.md", "R05_LEGACY_USER"),
        ("config/CLAUDE.md", "R05_NATIVE_USER"),
        ("CLAUDE.md", "R05_PROJECT\n@./skip.md"),
        ("skip.md", "R05_INCLUDED_FILE"),
        ("CLAUDE.local.md", "R05_LOCAL"),
        ("src/probe.rs", "a small child Read result"),
        ("extra/CLAUDE.md", "R05_EXTRA_ROOT"),
    ] {
        round05_write(&project.join(relative), text);
    }
}

fn round05_initial_exchange(
    project: &Path,
    flags: &[&str],
    extra_env: &[(&str, &str)],
    mut arguments: Value,
) -> Vec<Value> {
    arguments["description"] = json!("inspect initial instruction context");
    arguments["prompt"] = json!("Read src/probe.rs and report.");
    arguments["subagent_type"] = json!("general-purpose");
    let (url, captured, worker) = provider(vec![
        tool("r05-delegate", "Agent", arguments),
        tool("r05-read", "Read", json!({"file_path":"src/probe.rs"})),
        done(),
        done(),
    ]);
    let managed = project.join("managed");
    let mut env = vec![
        // Use the existing admin-owned-path override so no test reads machine policy.
        ("USER_TYPE", "ant"),
        (
            "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
            managed.to_str().unwrap(),
        ),
        ("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS", "1"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ("CODENESS_MAX_RETRIES", "0"),
    ];
    env.extend_from_slice(extra_env);
    let output = cli_with_options(project, &url, flags, &env);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = captured.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.join().unwrap();
    assert_eq!(
        requests.len(),
        4,
        "the parent -> child -> Read -> child -> parent exchange must run"
    );
    assert!(result(&requests[2], "r05-read").contains("small child Read result"));
    assert!(result(&requests[3], "r05-delegate").contains("done"));
    requests
}

#[test]
fn child_initial_instructions_follow_sources_exclusions_bare_and_extra_root_gates() {
    let all = [
        "R05_MANAGED",
        "R05_UPSTREAM_USER",
        "R05_LEGACY_USER",
        "R05_NATIVE_USER",
        "R05_PROJECT",
        "R05_INCLUDED_FILE",
        "R05_LOCAL",
        "R05_EXTRA_ROOT",
    ];
    for case in [
        "default",
        "user-only",
        "exclude",
        "disabled",
        "bare",
        "bare-extra",
        "bare-extra-without-optin",
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        round05_initial_files(&project);
        let extra = project.join("extra");
        let mut flags = Vec::new();
        let mut env = Vec::new();
        let expected: &[&str] = match case {
            "default" => &all[..7],
            "user-only" => {
                flags.extend(["--setting-sources", "user"]);
                &all[..4]
            }
            "exclude" => {
                flags.extend(["--settings", r#"{"claudeMdExcludes":["**/skip.md"]}"#]);
                &[
                    "R05_MANAGED",
                    "R05_UPSTREAM_USER",
                    "R05_LEGACY_USER",
                    "R05_NATIVE_USER",
                    "R05_PROJECT",
                    "R05_LOCAL",
                ]
            }
            "disabled" => {
                env.push(("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"));
                &[]
            }
            "bare" => {
                flags.push("--bare");
                &[]
            }
            "bare-extra" => {
                flags.extend(["--bare", "--add-dir", extra.to_str().unwrap()]);
                env.push(("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1"));
                &["R05_EXTRA_ROOT"]
            }
            "bare-extra-without-optin" => {
                flags.extend(["--bare", "--add-dir", extra.to_str().unwrap()]);
                &[]
            }
            _ => unreachable!(),
        };
        let requests = round05_initial_exchange(&project, &flags, &env, json!({}));
        for (turn, body) in requests[1..3].iter().enumerate() {
            let sent = body["messages"].to_string();
            for marker in all {
                let count = if expected.contains(&marker) { 1 } else { 0 };
                assert_eq!(
                    sent.matches(marker).count(),
                    count,
                    "{case}, child turn {turn}, {marker}: {sent}"
                );
            }
        }
    }
}

#[test]
fn a_child_with_a_different_cwd_rediscovers_its_own_root_instructions() {
    let scratch = tempfile::tempdir().unwrap();
    let parent = scratch.path().join("parent");
    round05_initial_files(&parent);
    let child = scratch.path().join("child");
    round05_write(&child.join("CLAUDE.md"), "R05_CHILD_CWD");
    round05_write(&child.join("src/probe.rs"), "a small child Read result");
    let requests = round05_initial_exchange(&parent, &[], &[], json!({"cwd":child}));
    assert!(requests[0]["messages"].to_string().contains("R05_PROJECT"));
    for body in &requests[1..3] {
        let sent = body["messages"].to_string();
        assert_eq!(sent.matches("R05_CHILD_CWD").count(), 1, "{sent}");
        assert!(
            sent.contains("R05_NATIVE_USER"),
            "the parent user home must remain selected: {sent}"
        );
        assert!(
            !sent.contains("R05_PROJECT"),
            "the parent access root is not an opted-in instruction root: {sent}"
        );
    }
}

#[test]
fn a_worktree_child_reads_instruction_content_from_its_checkout() {
    let scratch = tempfile::tempdir().unwrap();
    let project = scratch.path().join("project");
    round05_initial_files(&project);
    git(&project, &["init", "-q"]);
    git(&project, &["config", "user.email", "fixture@example.com"]);
    git(&project, &["config", "user.name", "Fixture"]);
    round05_write(&project.join("CLAUDE.md"), "R05_WORKTREE_HEAD");
    git(&project, &["add", "CLAUDE.md", "src/probe.rs"]);
    git(
        &project,
        &["commit", "-q", "-m", "initial instruction fixture"],
    );
    round05_write(&project.join("CLAUDE.md"), "R05_PARENT_DIRTY_INSTRUCTION");
    let requests = round05_initial_exchange(&project, &[], &[], json!({"isolation":"worktree"}));
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("R05_WORKTREE_HEAD")
    );
    for body in &requests[1..3] {
        let sent = body["messages"].to_string();
        assert_eq!(sent.matches("R05_WORKTREE_HEAD").count(), 1, "{sent}");
        assert!(
            sent.contains("worktrees"),
            "the instruction path must name the actual checkout: {sent}"
        );
    }
    // The shared eager loader also reads ancestor instructions. Since generated
    // worktrees physically live under the parent repo, this test intentionally
    // does not redefine the existing ancestor policy to reject the parent marker.
    assert_eq!(
        std::fs::read_to_string(project.join("CLAUDE.md")).unwrap(),
        "R05_PARENT_DIRTY_INSTRUCTION"
    );
}
