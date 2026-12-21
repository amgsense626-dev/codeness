//! Discovery-depth tests: a plugin's `.lsp.json` and `manifest.lspServers`
//! entries, resolved through `crate::plugins`, handed to [`LspServerPool`], and
//! driven against a scripted stdio server.
//!
//! The assertions read the JSON-RPC frames the server actually received, so the
//! chain "plugin declaration → env/substitution → scoped config → pool route →
//! initialize/didOpen/request" is proved on the wire. They also pin the two
//! launch-parity rules `LspClient::start` owns: a relative or empty
//! `workspaceFolder` is resolved the way Node's `pathToFileURL`/`getCwd()`
//! resolve it, and inherited credential-shaped variables are removed by default
//! while plugin metadata, ordinary env and explicit per-server env remain visible.

use super::*;
use crate::plugins;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

fn write_file(path: &Path, content: &str) {
    std::fs::write(path, content).expect("write");
}

fn read_frames(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("recorded frame is JSON"))
        .collect()
}

fn methods(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|frame| frame.get("method").and_then(Value::as_str))
        .collect()
}

/// A server that records every inbound frame, plus the two plugin environment
/// values, and answers `initialize` / `hover` / `shutdown` / `exit`.
///
/// `argv[1]` is the frame log, `argv[2]` the environment log. The environment is
/// snapshotted at startup so the test can prove `config.env` (including the
/// `CLAUDE_PLUGIN_ROOT` injected by discovery) reached the child process, not
/// merely the config struct.
const PLUGIN_SERVER: &str = r#"
import json, os, sys

log_path = sys.argv[1]
env_path = sys.argv[2]
with open(env_path, 'w', encoding='utf-8') as handle:
    json.dump({key: os.environ.get(key) for key in (
        'CLAUDE_PLUGIN_ROOT', 'CLAUDE_PLUGIN_DATA', 'LSP_DISCOVERY_MARKER',
        'LSP_SAFE_SETTING', 'OPENAI_API_KEY', 'INPUT_OPENAI_API_KEY',
        'LSP_CUSTOM_ACCESS_TOKEN', 'LSP_EXPLICIT_ACCESS_TOKEN',
        'CLAUDE_CODE_SUBPROCESS_ENV_SCRUB')}, handle)

def read_message(stream):
    headers = {}
    while True:
        line = stream.readline()
        if not line:
            return None
        text = line.decode('utf-8').rstrip('\r\n')
        if text == '':
            break
        name, _, value = text.partition(':')
        headers[name.strip().lower()] = value.strip()
    body = stream.read(int(headers['content-length']))
    return json.loads(body.decode('utf-8'))

def write_message(payload):
    body = json.dumps(payload).encode('utf-8')
    out = b'Content-Length: ' + str(len(body)).encode('ascii') + b'\r\n\r\n' + body
    sys.stdout.buffer.write(out)
    sys.stdout.buffer.flush()

def record(value):
    with open(log_path, 'a', encoding='utf-8') as handle:
        handle.write(json.dumps(value) + '\n')

stdin = sys.stdin.buffer
while True:
    message = read_message(stdin)
    if message is None:
        break
    record(message)
    method = message.get('method')
    if method == 'initialize':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'capabilities': {'hoverProvider': True}}})
    elif method == 'textDocument/hover':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {
            'contents': {'kind': 'plaintext', 'value': 'hovered from plugin'}}})
    elif method == 'shutdown':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif method == 'exit':
        break
    elif 'id' in message:
        write_message({'jsonrpc': '2.0', 'id': message['id'],
                       'error': {'code': -32601, 'message': 'method not found'}})
"#;

/// A plugin root with both discovery sources: `.lsp.json` contributes
/// `file-server` (`.filefake`), and `manifest.lspServers` contributes `inline`
/// (`.fake`) with `initializationOptions` and an explicit `workspaceFolder`.
struct Fixture {
    _root: tempfile::TempDir,
    plugin: PathBuf,
    workspace: PathBuf,
    ws: PathBuf,
    inline_log: PathBuf,
    inline_env: PathBuf,
    file_log: PathBuf,
    file_env: PathBuf,
    config_root: PathBuf,
    plugins_dir: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempdir();
        let plugin = root.path().join("plugin");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let ws = plugin.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let config_root = root.path().join("config");
        let plugins_dir = config_root.join("plugins");
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        write_file(&plugin.join("server.py"), PLUGIN_SERVER);

        let inline_log = plugin.join("frames.log");
        let inline_env = plugin.join("env.json");
        let file_log = plugin.join("file-frames.log");
        let file_env = plugin.join("file-env.json");

        // The manifest's inline record. `${CLAUDE_PLUGIN_ROOT}` in `args` is the
        // substitution under test: the server can only start if discovery
        // resolved it.
        let manifest = json!({
            "name": "fake-plugin",
            "version": "0.0.0",
            "lspServers": {
                "inline": {
                    "command": "python",
                    "args": [
                        "${CLAUDE_PLUGIN_ROOT}/server.py",
                        "${CLAUDE_PLUGIN_ROOT}/frames.log",
                        "${CLAUDE_PLUGIN_ROOT}/env.json"
                    ],
                    "extensionToLanguage": {".fake": "fakelang"},
                    "initializationOptions": {"lint": true},
                    "workspaceFolder": ws.to_string_lossy(),
                    "env": {
                        "LSP_EXPLICIT_ACCESS_TOKEN": "plugin-explicit-secret",
                        "LSP_SAFE_SETTING": "plugin-visible"
                    },
                }
            }
        });
        write_file(
            &plugin.join(".claude-plugin/plugin.json"),
            &manifest.to_string(),
        );

        let file_config = json!({
            "file-server": {
                "command": "python",
                "args": [
                    "${CLAUDE_PLUGIN_ROOT}/server.py",
                    "${CLAUDE_PLUGIN_ROOT}/file-frames.log",
                    "${CLAUDE_PLUGIN_ROOT}/file-env.json"
                ],
                "extensionToLanguage": {".filefake": "filelang"}
            }
        });
        write_file(&plugin.join(".lsp.json"), &file_config.to_string());

        Fixture {
            _root: root,
            plugin,
            workspace,
            ws,
            inline_log,
            inline_env,
            file_log,
            file_env,
            config_root,
            plugins_dir,
            home,
        }
    }
}

#[test]
fn plugin_discovery_drives_a_stdio_server_with_the_resolved_config() {
    let _env = crate::env_guard::EnvGuard::set_multiple(&[
        ("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "0"),
        ("LSP_DISCOVERY_MARKER", "inherited-visible"),
        ("OPENAI_API_KEY", "parent-provider-marker"),
        ("INPUT_OPENAI_API_KEY", "parent-input-marker"),
        ("LSP_CUSTOM_ACCESS_TOKEN", "parent-token-marker"),
        ("LSP_EXPLICIT_ACCESS_TOKEN", "parent-explicit-marker"),
    ]);
    let fixture = Fixture::new();
    let report = plugins::resolve_all_plugin_lsp_servers(
        &[fixture.plugin.clone()],
        &fixture.config_root,
        &fixture.plugins_dir,
    );
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let names: Vec<&str> = report
        .servers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "plugin:fake-plugin:file-server",
            "plugin:fake-plugin:inline"
        ],
        "`.lsp.json` first, manifest second, each scoped by plugin name"
    );

    let (_, inline) = report
        .servers
        .iter()
        .find(|(name, _)| name.ends_with(":inline"))
        .expect("the inline server survived discovery");
    assert_eq!(inline.extension_to_language[".fake"], "fakelang");
    assert_eq!(
        inline.initialization_options,
        Some(json!({"lint": true})),
        "initializationOptions is carried verbatim into the server config"
    );
    // `${CLAUDE_PLUGIN_ROOT}` is gone from args (the process could not start
    // otherwise) and the injected variable is present in the child env.
    let args = inline.args.as_ref().expect("args resolved");
    assert!(!args[0].contains("${CLAUDE_PLUGIN_ROOT}"), "{args:?}");
    assert!(args[0].ends_with("/server.py"), "{args:?}");
    let env = inline.env.as_ref().expect("plugin env injected");
    assert!(env.contains_key("CLAUDE_PLUGIN_ROOT"), "{env:?}");
    assert!(env.contains_key("CLAUDE_PLUGIN_DATA"), "{env:?}");

    let (pool, failures) = LspServerPool::new(&report.servers, &fixture.workspace, None);
    assert!(failures.is_empty(), "{failures:?}");
    let mut pool = pool.with_test_timing();
    assert_eq!(
        pool.server_name_for_file("main.fake"),
        Some("plugin:fake-plugin:inline")
    );
    assert_eq!(
        pool.server_name_for_file("main.filefake"),
        Some("plugin:fake-plugin:file-server")
    );

    let runtime = LspToolRuntime::new(&fixture.workspace, &fixture.home);
    let context = runtime.context();
    let inline_file = fixture.workspace.join("main.fake");
    write_file(&inline_file, "fake content");
    let hover = |file: &Path| {
        json!({
            "operation": "hover",
            "filePath": file.to_string_lossy(),
            "line": 1,
            "character": 1,
        })
    };
    let output = call(Some(&mut pool), &hover(&inline_file), &context).expect("call");
    assert_eq!(output.result, "hovered from plugin");
    assert_eq!(output.result_count, Some(1));
    assert_eq!(output.file_count, Some(1));

    // The second discovered server routes by its own extension and carries the
    // default `initializationOptions` (`{}`), proving the pool did not reuse the
    // first config.
    let file_file = fixture.workspace.join("main.filefake");
    write_file(&file_file, "x");
    let output = call(Some(&mut pool), &hover(&file_file), &context).expect("call");
    assert_eq!(output.result, "hovered from plugin");

    pool.shutdown().expect("shutdown both servers");

    let frames = read_frames(&fixture.inline_log);
    assert_eq!(
        methods(&frames),
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/hover",
            "shutdown",
            "exit"
        ],
        "{frames:#?}"
    );
    let initialize = &frames[0];
    assert_eq!(initialize["jsonrpc"], "2.0");
    assert_eq!(initialize["id"], json!(0));
    let params = &initialize["params"];
    assert!(params["processId"].as_u64().is_some(), "{params:#?}");
    assert_eq!(
        params["initializationOptions"],
        json!({"lint": true}),
        "plugin initializationOptions reached the server"
    );
    let ws_text = fixture.ws.to_string_lossy().into_owned();
    let ws_uri = path_to_file_url(&ws_text, cfg!(windows));
    assert_eq!(params["rootPath"], json!(ws_text));
    assert_eq!(params["rootUri"], json!(ws_uri));
    assert_eq!(params["workspaceFolders"][0]["uri"], json!(ws_uri));
    assert_eq!(params["workspaceFolders"][0]["name"], json!("ws"));
    assert_eq!(
        params["capabilities"]["general"]["positionEncodings"],
        json!(["utf-16"])
    );

    let did_open = &frames[2]["params"]["textDocument"];
    assert_eq!(did_open["languageId"], json!("fakelang"));
    assert_eq!(did_open["version"], json!(1));
    assert_eq!(did_open["text"], json!("fake content"));
    assert!(
        did_open["uri"].as_str().unwrap().ends_with("/main.fake"),
        "{did_open:#?}"
    );
    assert_eq!(
        frames[3]["params"]["position"],
        json!({"line": 0, "character": 0}),
        "1-based input is converted to 0-based LSP coordinates"
    );

    // Plugin metadata and ordinary env survive the inherited credential scrub.
    let child_env: Value =
        serde_json::from_str(&std::fs::read_to_string(&fixture.inline_env).unwrap()).unwrap();
    assert_eq!(
        child_env["CLAUDE_PLUGIN_ROOT"],
        json!(env["CLAUDE_PLUGIN_ROOT"]),
        "{child_env:?}"
    );
    assert_eq!(
        child_env["CLAUDE_PLUGIN_DATA"],
        json!(env["CLAUDE_PLUGIN_DATA"])
    );
    assert_eq!(
        child_env["LSP_DISCOVERY_MARKER"],
        json!("inherited-visible")
    );
    assert_eq!(child_env["LSP_SAFE_SETTING"], json!("plugin-visible"));
    assert_eq!(
        child_env["CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"],
        json!("0"),
        "LSP credential scrubbing is always on even when the legacy flag is false"
    );
    assert_eq!(
        child_env["LSP_EXPLICIT_ACCESS_TOKEN"],
        json!("plugin-explicit-secret"),
        "an explicit per-server env entry may intentionally grant a secret"
    );
    for key in [
        "OPENAI_API_KEY",
        "INPUT_OPENAI_API_KEY",
        "LSP_CUSTOM_ACCESS_TOKEN",
    ] {
        assert!(
            child_env[key].is_null(),
            "inherited {key} leaked: {child_env:?}"
        );
    }
    // The substituted root is Node's plain `plugin.path`, not Rust's
    // canonicalized `\\?\...` form (the r124 row-4 leak): the same string reaches
    // `args` and the child environment, so a server would see the prefix.
    let root_text = child_env["CLAUDE_PLUGIN_ROOT"].as_str().expect("root");
    assert!(!root_text.contains(r"\\?\"), "{root_text}");
    assert!(
        Path::new(root_text).is_absolute(),
        "the substituted root is absolute: {root_text}"
    );
    assert_eq!(
        Path::new(root_text)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("plugin"),
        "{root_text}"
    );
    assert!(child_env["CLAUDE_PLUGIN_DATA"].as_str().is_some());

    // The `.lsp.json` server received the default options and the pool's
    // workspace root, not the sibling's workspaceFolder.
    let file_frames = read_frames(&fixture.file_log);
    assert_eq!(
        methods(&file_frames),
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/hover",
            "shutdown",
            "exit"
        ],
        "{file_frames:#?}"
    );
    let file_params = &file_frames[0]["params"];
    assert_eq!(file_params["initializationOptions"], json!({}));
    let workspace_text = fixture.workspace.to_string_lossy().into_owned();
    assert_eq!(file_params["rootPath"], json!(workspace_text));
    assert_eq!(
        file_params["rootUri"],
        json!(path_to_file_url(&workspace_text, cfg!(windows)))
    );
    assert_eq!(
        file_frames[2]["params"]["textDocument"]["languageId"],
        json!("filelang")
    );
    let file_child_env: Value =
        serde_json::from_str(&std::fs::read_to_string(&fixture.file_env).unwrap()).unwrap();
    assert_eq!(
        file_child_env["CLAUDE_PLUGIN_ROOT"],
        json!(inline.env.as_ref().unwrap()["CLAUDE_PLUGIN_ROOT"]),
        "both sources receive the same injected plugin root"
    );
}

/// `LSPServerInstance.ts:164` is `config.workspaceFolder || getCwd()`, and the
/// URI comes from `pathToFileURL(workspaceFolder)`, which absolutizes a relative
/// value against the process cwd (measured under node:
/// `pathToFileURL('rel/sub')` → `file:///<cwd>/rel/sub`). `rootPath` is the raw
/// configured string. The pool's workspace root stands in for the process cwd,
/// which is the same value `main.rs:6470` supplies.
#[test]
fn a_relative_workspace_folder_is_resolved_for_the_uri_but_root_path_stays_raw() {
    let root = tempdir();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("ws")).unwrap();
    let script = root.path().join("server.py");
    write_file(&script, PLUGIN_SERVER);
    let log = root.path().join("frames.log");
    let env_log = root.path().join("env.json");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log.to_string_lossy().into_owned(),
            env_log.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".fake".to_string(), "fakelang".to_string())]),
        workspace_folder: Some("ws".to_string()),
        ..LspServerConfig::default()
    };
    let client = LspClient::start("relative", &config, &workspace, None)
        .expect("a relative workspaceFolder resolves against the workspace root")
        .with_read_timeout(Duration::from_secs(30));
    client.stop().unwrap();

    let frames = read_frames(&log);
    let params = &frames[0]["params"];
    let expected = path_to_file_url(&workspace.join("ws").to_string_lossy(), cfg!(windows));
    assert_eq!(
        params["rootPath"],
        json!("ws"),
        "rootPath is the raw config"
    );
    assert_eq!(params["rootUri"], json!(expected), "rootUri is absolute");
    assert_eq!(
        params["workspaceFolders"][0]["uri"], params["rootUri"],
        "both URI fields agree"
    );
}

/// JavaScript's empty string is falsy, so `""` behaves like an absent
/// `workspaceFolder`: `getCwd()` supplies the root, not `current_dir("")`.
#[test]
fn an_empty_workspace_folder_falls_back_to_the_workspace_root() {
    let root = tempdir();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let script = root.path().join("server.py");
    write_file(&script, PLUGIN_SERVER);
    let log = root.path().join("frames.log");
    let env_log = root.path().join("env.json");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log.to_string_lossy().into_owned(),
            env_log.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".fake".to_string(), "fakelang".to_string())]),
        workspace_folder: Some(String::new()),
        ..LspServerConfig::default()
    };
    let client = LspClient::start("empty", &config, &workspace, None)
        .expect("an empty workspaceFolder is treated as absent")
        .with_read_timeout(Duration::from_secs(30));
    client.stop().unwrap();

    let frames = read_frames(&log);
    let workspace_text = workspace.to_string_lossy().into_owned();
    let params = &frames[0]["params"];
    assert_eq!(params["rootPath"], json!(workspace_text));
    assert_eq!(
        params["rootUri"],
        json!(path_to_file_url(&workspace_text, cfg!(windows)))
    );
}

/// Provider, cloud and token-like inherited names are scrubbed by default,
/// independent of the general subprocess flag; ordinary env and explicit
/// plugin entries remain available under the per-server grant policy.
#[test]
fn lsp_environment_policy_scrubs_credential_shaped_names_by_default() {
    assert!(is_lsp_secret_env_name("OPENAI_API_KEY"));
    assert!(is_lsp_secret_env_name("INPUT_OPENAI_API_KEY"));
    assert!(is_lsp_secret_env_name("CUSTOM_PROVIDER_ACCESS_TOKEN"));
    assert!(is_lsp_secret_env_name("LSP_PLUGIN_CLIENT_CERTIFICATE_PATH"));
    assert!(!is_lsp_secret_env_name("CLAUDE_PLUGIN_ROOT"));
    assert!(!is_lsp_secret_env_name("LSP_DISCOVERY_MARKER"));

    let names = [
        "OPENAI_API_KEY",
        "INPUT_OPENAI_API_KEY",
        "CUSTOM_PROVIDER_ACCESS_TOKEN",
        "CLAUDE_PLUGIN_ROOT",
        "LSP_DISCOVERY_MARKER",
    ]
    .map(std::ffi::OsString::from);
    let scrubbed = lsp_secret_env_names(names);
    let scrubbed: Vec<String> = scrubbed
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        scrubbed,
        [
            "OPENAI_API_KEY",
            "INPUT_OPENAI_API_KEY",
            "CUSTOM_PROVIDER_ACCESS_TOKEN"
        ]
    );
}

/// A `.lsp.json` is one `z.record(...).safeParse`, so a *shape* failure rejects
/// the whole document. `restartOnCrash` / `shutdownTimeout` are schema-valid
/// fields (`schemas.ts:777-786`) whose "not yet implemented" throw happens later
/// in `createLSPServerInstance` (`LSPServerInstance.ts:95-103`), inside
/// `LSPServerManager.initialize`'s per-server catch (`:136-144`). The document
/// therefore keeps its valid siblings and the pool drops only the offender.
#[test]
fn a_document_keeps_valid_siblings_when_one_config_fails_late_validation() {
    let raw = r#"{
        "ok": {"command": "srv", "extensionToLanguage": {".x": "x"}},
        "late": {"command": "srv2", "extensionToLanguage": {".y": "y"}, "restartOnCrash": true}
    }"#;
    let parsed = parse_lsp_server_configs(raw)
        .expect("restartOnCrash is a schema-valid field, not a parse failure");
    let names: Vec<&str> = parsed.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["ok", "late"], "key order is preserved");

    let root = tempdir();
    let (pool, failures) = LspServerPool::new(&parsed, root.path(), None);
    assert_eq!(pool.server_count(), 1, "only `late` is dropped");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "late");
    assert!(
        failures[0]
            .1
            .contains("restartOnCrash is not yet implemented"),
        "{}",
        failures[0].1
    );
    assert_eq!(pool.server_name_for_file("a.x"), Some("ok"));
    assert_eq!(pool.server_name_for_file("a.y"), None);
}

// ============================================================================
// `.lsp.json` as its own source: validation, blast radius, legacy messages
// ============================================================================

/// A bare plugin tree: one manifest, an optional `.lsp.json`, and the isolated
/// config/plugins roots resolution needs. No server is ever spawned.
struct Tree {
    _root: tempfile::TempDir,
    plugin: PathBuf,
    config_root: PathBuf,
    plugins_dir: PathBuf,
}

impl Tree {
    fn new(manifest: &str, lsp_json: Option<&str>) -> Self {
        let root = tempdir();
        let plugin = root.path().join("plugin");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        write_file(&plugin.join(".claude-plugin/plugin.json"), manifest);
        if let Some(content) = lsp_json {
            write_file(&plugin.join(".lsp.json"), content);
        }
        let config_root = root.path().join("config");
        let plugins_dir = config_root.join("plugins");
        Tree {
            _root: root,
            plugin,
            config_root,
            plugins_dir,
        }
    }

    fn report(&self) -> plugins::PluginLspServerReport {
        plugins::resolve_all_plugin_lsp_servers(
            &[self.plugin.clone()],
            &self.config_root,
            &self.plugins_dir,
        )
    }

    fn names(&self, report: &plugins::PluginLspServerReport) -> Vec<String> {
        report
            .servers
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// Malformed JSON is a *read* failure to legacy's `catch`, not a zod failure:
/// it logs `Failed to read/parse .lsp.json in plugin {name}: {message}` and
/// records `Failed to parse JSON: {message}` on the `lsp-config-invalid` error
/// (`lspPluginIntegration.ts:86-105`). Both strings are pinned here.
#[test]
fn a_malformed_lsp_json_is_rejected_with_the_legacy_messages() {
    let tree = Tree::new(r#"{"name":"probe"}"#, Some(r#"{"s": "#));
    let report = tree.report();
    assert!(report.servers.is_empty(), "{:?}", tree.names(&report));
    assert_eq!(report.diagnostics.len(), 1, "{:?}", report.diagnostics);
    let diagnostic = &report.diagnostics[0];
    assert!(
        diagnostic
            .message
            .starts_with("Failed to read/parse .lsp.json in plugin probe: "),
        "{}",
        diagnostic.message
    );
    assert!(
        diagnostic
            .validation_error
            .as_deref()
            .is_some_and(|text| text.starts_with("Failed to parse JSON: ")),
        "{:?}",
        diagnostic.validation_error
    );
    assert_eq!(diagnostic.field, "lspServers..lsp.json");
}

/// A schema failure takes the `safeParse` arm, whose logged wrapper is
/// `LSP config validation failed for .lsp.json in plugin {name}: …` and whose
/// recorded `validationError` is the bare zod text.
#[test]
fn a_schema_invalid_lsp_json_is_rejected_with_the_legacy_message() {
    let tree = Tree::new(r#"{"name":"probe"}"#, Some(r#"{"s":{"command":"srv"}}"#));
    let report = tree.report();
    assert!(report.servers.is_empty(), "{:?}", tree.names(&report));
    assert_eq!(report.diagnostics.len(), 1, "{:?}", report.diagnostics);
    let diagnostic = &report.diagnostics[0];
    let validation = diagnostic.validation_error.as_deref().expect("recorded");
    assert_eq!(
        diagnostic.message,
        format!("LSP config validation failed for .lsp.json in plugin probe: {validation}")
    );
    assert!(validation.contains("extensionToLanguage"), "{validation}");
}

/// One valid `.lsp.json` is one server entry, resolved without starting
/// anything: the pool registers a `Stopped` instance, which is the state
/// `isLspConnected()` counts (`LSPServerManager.ts:120-121`,
/// `LSPServerInstance.ts:113`).
#[test]
fn a_valid_lsp_json_yields_one_server_entry_without_starting_it() {
    let tree = Tree::new(
        r#"{"name":"probe"}"#,
        Some(
            r#"{"s":{"command":"srv-no-such-binary","extensionToLanguage":{".probe":"probelang"}}}"#,
        ),
    );
    let report = tree.report();
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert_eq!(tree.names(&report), ["plugin:probe:s"]);
    let (_, config) = &report.servers[0];
    assert_eq!(config.command, "srv-no-such-binary");
    assert_eq!(config.extension_to_language[".probe"], "probelang");

    let (pool, failures) = LspServerPool::new(&report.servers, &tree.plugin, None);
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(pool.state_of("plugin:probe:s"), Some(ServerState::Stopped));
    assert!(
        pool.is_lsp_connected(),
        "a configured, stopped server counts"
    );
    assert_eq!(pool.server_name_for_file("x.probe"), Some("plugin:probe:s"));
}

/// Legacy's `.lsp.json` read swallows ENOENT and nothing else
/// (`lspPluginIntegration.ts:86-88`). A directory at that path is a real read
/// failure, so it must be reported — the previous `is_file()` guard treated it
/// as an absent source and stayed silent.
#[test]
fn an_existing_but_unreadable_lsp_json_is_reported_instead_of_skipped() {
    let tree = Tree::new(r#"{"name":"probe"}"#, None);
    std::fs::create_dir_all(tree.plugin.join(plugins::LSP_CONFIG_FILENAME)).unwrap();
    let report = tree.report();
    assert!(report.servers.is_empty(), "{:?}", tree.names(&report));
    assert_eq!(report.diagnostics.len(), 1, "{:?}", report.diagnostics);
    assert!(
        report.diagnostics[0]
            .message
            .starts_with("Failed to read/parse .lsp.json in plugin probe: "),
        "{}",
        report.diagnostics[0].message
    );
}

/// The two sources are independent: a rejected `.lsp.json` contributes nothing
/// and does not stop `manifest.lspServers` from loading (oracle `F`). An inline
/// entry, by contrast, is part of `PluginManifestSchema`, so one bad record
/// fails validation at load and the plugin never activates at all.
#[test]
fn a_bad_lsp_json_does_not_take_the_manifest_source_down() {
    let tree = Tree::new(
        r#"{"name":"probe","lspServers":{"inline":{"command":"inline","extensionToLanguage":{".x":"x"}}}}"#,
        Some(r#"{"file":{"command":"file"}}"#),
    );
    let report = tree.report();
    assert_eq!(
        tree.names(&report),
        ["plugin:probe:inline"],
        "the manifest source survives the file source's rejection"
    );
    assert_eq!(report.diagnostics.len(), 1, "{:?}", report.diagnostics);
    assert!(
        report.diagnostics[0]
            .message
            .starts_with("LSP config validation failed for .lsp.json in plugin probe: "),
        "{}",
        report.diagnostics[0].message
    );

    // Inline entries are part of `PluginManifestSchema`, so a bad one drops the
    // whole plugin at load, before activation.
    let dir = tempdir();
    let plugin = dir.path().join("probe");
    std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    write_file(
        &plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"probe","lspServers":{"ok":{"command":"ok","extensionToLanguage":{".o":"o"}},"bad":{"command":"has space","extensionToLanguage":{".x":"x"}}}}"#,
    );
    let error = plugins::load(&plugin).unwrap_err().to_string();
    assert!(
        error.contains("lspServers.bad.command: Command should not contain spaces"),
        "{error}"
    );
}
