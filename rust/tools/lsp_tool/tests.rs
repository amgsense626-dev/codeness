//! Tests for the `LSP` tool port.
//!
//! Two kinds: pure functions pinned against the recorded Node/bun probes, and a
//! spawned fake stdio language server (python, the same fixture runtime
//! `mcp.rs`'s stdio tests use) that the real client talks to, so the
//! initialize → initialized → didOpen → request sequence is asserted on the wire
//! rather than argued from source.
use super::*;
// The display helpers are `pub` inside the private `formatters` module; this
// child module can reach them the way `lsp_tool` itself does.
use super::formatters::{format_uri, relative_path};
use crate::lsp_diagnostics::{LspDiagnosticRegistry, Severity};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The framing bytes the oracle recorded for the real `StreamMessageWriter`
/// (`.tmp-vim-probe/lsp-framing-oracle.ts`): a 114-byte body yields 137 bytes
/// total, header `Content-Length: 114\r\n\r\n`, and no `Content-Type`.
const PROBE_INITIALIZE_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":4242,"rootUri":"file:///x","capabilities":{}}}"#;

fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

/// A temp dir guaranteed to live outside this workspace checkout.
///
/// `tempdir()` roots at the ambient temp location, which a hostile or
/// redirected `TMP` can point inside the checkout — then the directory is
/// inside a git repository and `git check-ignore` no longer exits 128.
/// Prove the directory really is outside the checkout so a future
/// regression of the rooting rule fails loudly instead of silently
/// asserting against the wrong repository.
fn outside_workspace_tempdir() -> tempfile::TempDir {
    let workspace = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let temp = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp dir");
    assert!(
        !temp.starts_with(&workspace),
        "ambient temp dir {temp:?} is inside workspace {workspace:?}"
    );
    tempfile::tempdir().expect("tempdir outside workspace")
}

fn write_file(path: &std::path::Path, content: &str) {
    std::fs::write(path, content).expect("write");
}

// ============================================================================
// Framing
// ============================================================================

#[test]
fn frame_header_matches_vscode_jsonrpc_writer() {
    let frame = encode_frame(PROBE_INITIALIZE_BODY);
    assert_eq!(frame.len(), 137, "124 header + body: {frame:?}");
    let text = String::from_utf8(frame).unwrap();
    assert!(text.starts_with("Content-Length: 114\r\n\r\n"), "{text}");
    assert!(!text.contains("Content-Type"), "{text}");
}

#[test]
fn frame_length_counts_utf8_bytes_not_chars() {
    // A non-ASCII body proves the header is a byte count (`buffer.byteLength`).
    let body = r#"{"m":"é"}"#;
    let frame = encode_frame(body);
    let header = String::from_utf8_lossy(&frame[..frame.len() - body.len()]).into_owned();
    assert_eq!(
        header,
        format!("Content-Length: {}\r\n\r\n", body.as_bytes().len())
    );
}

#[test]
fn reader_handles_split_and_coalesced_frames() {
    let first = encode_frame(r#"{"jsonrpc":"2.0","id":0,"result":{"ok":true}}"#);
    let second = encode_frame(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#);
    let mut stream = first.clone();
    stream.extend_from_slice(&second);

    let mut reader = FrameReader::new();
    // Deliver it one byte at a time: nothing parses until the frame is whole.
    let mut got = Vec::new();
    for index in 0..stream.len() {
        reader.push(&stream[index..index + 1]);
        while let Some(frame) = reader.next_frame().unwrap() {
            got.push(frame);
        }
    }
    assert_eq!(got.len(), 2, "both frames reassembled from single bytes");
    assert_eq!(
        got[0],
        Frame::Message(Json::parse(r#"{"jsonrpc":"2.0","id":0,"result":{"ok":true}}"#).unwrap())
    );
    match &got[1] {
        Frame::Message(json) => assert_eq!(
            json.get("method").and_then(Json::as_str),
            Some("initialized")
        ),
        other => panic!("unexpected frame {other:?}"),
    }
}

#[test]
fn reader_reports_legacy_header_errors() {
    // `messageReader.js:140` — no Content-Length.
    let mut reader = FrameReader::new();
    reader.push(b"X-Whatever: 1\r\n\r\n{}");
    let error = reader.next_frame().unwrap_err().to_string();
    assert!(
        error.starts_with("Header must provide a Content-Length property."),
        "{error}"
    );
    // `:145` — a non-numeric one.
    let mut reader = FrameReader::new();
    reader.push(b"Content-Length: twelve\r\n\r\n{}");
    let error = reader.next_frame().unwrap_err().to_string();
    assert!(
        error.contains("Content-Length value must be a number. Got twelve"),
        "{error}"
    );
}

// ============================================================================
// URIs
// ============================================================================

#[test]
fn path_to_file_url_matches_the_probe_table() {
    // Every expectation is a value `pathToFileURL` printed in
    // `.tmp-vim-probe/lsp-uri-oracle.ts` / `lsp-encode-set.ts`.
    let cases = [
        ("C:\\a\\b.ts", "file:///C:/a/b.ts"),
        ("C:\\a b\\c#d.ts", "file:///C:/a%20b/c%23d.ts"),
        ("C:\\a\\b?c.ts", "file:///C:/a/b%3Fc.ts"),
        ("C:\\a\\b%c.ts", "file:///C:/a/b%25c.ts"),
        ("C:\\a\\b[c].ts", "file:///C:/a/b%5Bc%5D.ts"),
        ("C:\\a\\é\\b.ts", "file:///C:/a/%C3%A9/b.ts"),
        ("C:\\a\\..\\b.ts", "file:///C:/b.ts"),
        ("C:\\a\\b\\", "file:///C:/a/b/"),
        ("C:\\", "file:///C:/"),
        ("\\\\server\\share\\x.ts", "file://server/share/x.ts"),
        ("C:\\a\"b.ts", "file:///C:/a%22b.ts"),
        ("C:\\a<b>.ts", "file:///C:/a%3Cb%3E.ts"),
        ("C:\\a`b.ts", "file:///C:/a%60b.ts"),
        ("C:\\a{b}.ts", "file:///C:/a%7Bb%7D.ts"),
    ];
    for (path, expected) in cases {
        assert_eq!(path_to_file_url(path, true), expected, "path {path:?}");
    }
    // The drive letter's case is preserved (measured: `c:\a\b.ts` stays `c:`).
    assert_eq!(path_to_file_url("c:\\a\\b.ts", true), "file:///c:/a/b.ts");
    // POSIX side of the same function.
    assert_eq!(path_to_file_url("/tmp/a.ts", false), "file:///tmp/a.ts");
    assert_eq!(
        path_to_file_url("/tmp/b c.ts", false),
        "file:///tmp/b%20c.ts"
    );
}

#[test]
fn file_url_to_path_matches_the_probe_table() {
    let conversions = [
        (
            "file:///C:/a/b.ts",
            UriConversion::Path("C:\\a\\b.ts".into()),
        ),
        (
            "file:///C:/a%20b/c.ts",
            UriConversion::Path("C:\\a b\\c.ts".into()),
        ),
        (
            "file:///c:/a/b.ts",
            UriConversion::Path("c:\\a\\b.ts".into()),
        ),
        (
            "file:///C|/a/b.ts",
            UriConversion::Path("C:\\a\\b.ts".into()),
        ),
        (
            "file:///C:/a/b.ts?q=1",
            UriConversion::Path("C:\\a\\b.ts".into()),
        ),
        (
            "file:///C:/a/b.ts#frag",
            UriConversion::Path("C:\\a\\b.ts".into()),
        ),
        (
            "file:///C:/a%zz/b.ts",
            UriConversion::Path("C:\\a%zz\\b.ts".into()),
        ),
        // A POSIX-shaped URI is invalid on a Windows host — measured throw.
        (
            "file:///tmp/a.ts",
            UriConversion::Throws("File URL path must be an absolute path".into()),
        ),
        (
            "/not/a/url",
            UriConversion::Throws("The URL must be of scheme file".into()),
        ),
    ];
    for (uri, expected) in conversions {
        assert_eq!(file_url_to_path(uri, true), expected, "uri {uri}");
    }
    // UNC keeps a backslash path, and POSIX resolves cleanly.
    assert_eq!(
        file_url_to_path("file://server/share/x.ts", true),
        UriConversion::Path("\\\\server\\share\\x.ts".into())
    );
    assert_eq!(
        file_url_to_path("file:///tmp/a.ts", false),
        UriConversion::Path("/tmp/a.ts".into())
    );
}

#[test]
fn diagnostic_uri_resolver_falls_back_like_passive_feedback() {
    // Host-independent half: a non-`file://` URI is handed straight back.
    assert_eq!(resolve_diagnostic_uri("untitled:1"), "untitled:1");
    assert_eq!(
        resolve_diagnostic_uri("/already/a/path.ts"),
        "/already/a/path.ts"
    );
    // Host-dependent half: which `file://` URI converts and which one throws is
    // `fileURLToPath`'s platform behaviour, so each side is pinned to the shape
    // measured for it rather than discovered from the machine running the suite.
    // On Windows the throw case is POSIX-shaped (measured in
    // .tmp-vim-probe/lsp-uri-oracle.ts); the fallback keeping the original text is
    // the `catch { uri = params.uri }` branch this wrapper exists to model.
    if cfg!(windows) {
        assert_eq!(resolve_diagnostic_uri("file:///C:/a.ts"), "C:\\a.ts");
        assert_eq!(
            resolve_diagnostic_uri("file:///tmp/a.ts"),
            "file:///tmp/a.ts",
            "a URI this host rejects is passed through unchanged"
        );
    } else {
        // Unmeasured on this host (every POSIX-shaped conversion throws here), so
        // only the total property is asserted: it never panics.
        assert!(
            resolve_diagnostic_uri("file:///tmp/a.ts").starts_with('/')
                || resolve_diagnostic_uri("file:///tmp/a.ts") == "file:///tmp/a.ts"
        );
    }
}

#[test]
fn loose_uri_path_is_not_file_url_to_path() {
    // `LSPTool.ts:538-550` strips `file://` and only the drive's leading slash;
    // unlike `fileURLToPath` it keeps forward separators and never throws.
    assert_eq!(uri_to_file_path_loose("file:///C:/a.ts"), "C:/a.ts");
    assert_eq!(uri_to_file_path_loose("file:///tmp/a.ts"), "/tmp/a.ts");
    assert_eq!(
        uri_to_file_path_loose("file:///C:/Program%20Files/a.ts"),
        "C:/Program Files/a.ts"
    );
    // A malformed escape keeps the un-decoded text (the `catch` branch).
    assert_eq!(uri_to_file_path_loose("file:///C:/a%zz.ts"), "C:/a%zz.ts");
}

// ============================================================================
// Config validation
// ============================================================================

fn config(command: &str, extensions: &[&str]) -> LspServerConfig {
    let mut extension_to_language = HashMap::new();
    for extension in extensions {
        extension_to_language.insert((*extension).to_string(), "typescript".to_string());
    }
    LspServerConfig {
        command: command.to_string(),
        extension_to_language,
        ..LspServerConfig::default()
    }
}

#[test]
fn server_config_guards_run_in_legacy_order() {
    let spaced = config("npx skills", &[".ts"]);
    assert_eq!(
        validate_server_config("s", &spaced)
            .unwrap_err()
            .to_string(),
        "Command should not contain spaces. Use args array for arguments."
    );
    // An absolute command may contain spaces (the refine only rejects relative ones).
    assert!(validate_server_config("s", &config("/usr/bin/env run", &[".ts"])).is_ok());
    let empty = config("", &[".ts"]);
    assert_eq!(
        validate_server_config("srv", &empty)
            .unwrap_err()
            .to_string(),
        "Server srv missing required 'command' field"
    );
    let no_extensions = config("x", &[]);
    assert_eq!(
        validate_server_config("srv", &no_extensions)
            .unwrap_err()
            .to_string(),
        "Server srv missing required 'extensionToLanguage' field"
    );
    let mut restart = config("x", &[".ts"]);
    restart.restart_on_crash = Some(true);
    assert_eq!(
        validate_server_config("vue", &restart)
            .unwrap_err()
            .to_string(),
        "LSP server 'vue': restartOnCrash is not yet implemented. Remove this field from the configuration."
    );
    let mut shutdown = config("x", &[".ts"]);
    shutdown.shutdown_timeout = Some(1000);
    assert_eq!(
        validate_server_config("vue", &shutdown)
            .unwrap_err()
            .to_string(),
        "LSP server 'vue': shutdownTimeout is not yet implemented. Remove this field from the configuration."
    );
}

#[test]
fn lsp_json_file_is_parsed_in_key_order_and_validated() {
    let raw = r#"{"a":{"command":"ts","extensionToLanguage":{".ts":"typescript"}},"b":{"command":"","extensionToLanguage":{".py":"python"}}}"#;
    let error = parse_lsp_server_configs(raw).unwrap_err().to_string();
    assert!(
        error.contains("missing required 'command' field"),
        "{error}"
    );
    let raw = r#"{"b":{"command":"py","extensionToLanguage":{".py":"python"}},"a":{"command":"ts","extensionToLanguage":{".ts":"typescript"}}}"#;
    let parsed = parse_lsp_server_configs(raw).unwrap();
    assert_eq!(parsed.len(), 2);
    // File order survives, so extension collisions resolve to the first server.
    assert_eq!(parsed[0].0, "b");
    assert_eq!(parsed[1].0, "a");
    assert_eq!(
        parsed[1].1.transport, "stdio",
        "transport defaults to stdio"
    );
}

// ============================================================================
// Schema and validateInput
// ============================================================================

#[test]
fn definition_carries_the_legacy_identity() {
    let definition = definition();
    assert_eq!(definition.name, "LSP");
    assert_eq!(definition.description, DESCRIPTION);
    assert!(definition.defer_loading, "shouldDefer: true");
    // `searchHint` (`LSPTool.ts:129`) is what `ToolSearch` scores at +4; the
    // description alone does not contain most of its words (e.g. the plural
    // "definitions"), so a hint-only query proves the field is carried.
    assert_eq!(definition.search_hint.as_deref(), Some(SEARCH_HINT));
    assert_eq!(
        SEARCH_HINT,
        "code intelligence (definitions, references, symbols, hover)"
    );
    let schema = &definition.input_schema;
    assert_eq!(
        schema["properties"]["operation"]["enum"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    assert_eq!(
        schema["additionalProperties"],
        json!(false),
        "z.strictObject"
    );
    assert_eq!(
        schema["required"].as_array().unwrap().len(),
        4,
        "all four keys are required"
    );
    assert_eq!(
        schema["properties"]["line"]["description"],
        "The line number (1-based, as shown in editors)"
    );
    // `z.number().int().positive()` also emits Zod's safe-integer ceiling
    // (`LSPTool.ts:128`); the TS probe's `input_schema` carries it on both
    // position fields, between `exclusiveMinimum` and `description`.
    for key in ["line", "character"] {
        assert_eq!(schema["properties"][key]["exclusiveMinimum"], json!(0));
        assert_eq!(
            schema["properties"][key]["maximum"],
            json!(9007199254740991i64)
        );
    }
    // Byte order of the emitted object, not just the values.
    let encoded = serde_json::to_string(schema).unwrap();
    assert!(
        encoded.contains(
            r#""line":{"type":"integer","exclusiveMinimum":0,"maximum":9007199254740991,"description":"#,
        ),
        "{encoded}"
    );
    assert!(
        encoded.contains(
            r#""character":{"type":"integer","exclusiveMinimum":0,"maximum":9007199254740991,"description":"#,
        ),
        "{encoded}"
    );
}

#[test]
fn gate_is_enable_lsp_tool_and_off_by_default() {
    // Unset is falsy through `isEnvTruthy`, so the tool is not in the pool.
    let key = "ENABLE_LSP_TOOL";
    {
        let _env = crate::env_guard::EnvGuard::remove(key);
        assert!(!enabled_from_env(), "ENABLE_LSP_TOOL must default to off");
    }
    {
        let _env = crate::env_guard::EnvGuard::set(key, "0");
        assert!(!enabled_from_env(), "'0' is not truthy");
    }
    {
        let _env = crate::env_guard::EnvGuard::set(key, " TRUE ");
        assert!(enabled_from_env(), "trimmed + case-insensitive");
    }
}

#[test]
fn input_shape_rejects_each_legacy_case() {
    assert!(
        check_input_shape(&json!({
            "operation": "hover", "filePath": "a.ts", "line": 1, "character": 1
        }))
        .is_ok()
    );
    assert!(!is_valid_lsp_operation("codeAction"));
    let bad_operation =
        check_input_shape(&json!({"operation":"nope","filePath":"a","line":1,"character":1}))
            .unwrap_err();
    assert!(bad_operation.contains("invalid_value"), "{bad_operation}");
    let zero_line =
        check_input_shape(&json!({"operation":"hover","filePath":"a","line":0,"character":1}))
            .unwrap_err();
    assert!(zero_line.contains("\"line\""), "{zero_line}");
    let fraction =
        check_input_shape(&json!({"operation":"hover","filePath":"a","line":1.5,"character":1}))
            .unwrap_err();
    assert!(fraction.contains("\"line\""), "{fraction}");
    let extra = check_input_shape(&json!({
        "operation":"hover","filePath":"a","line":1,"character":1,"other":true
    }))
    .unwrap_err();
    assert!(extra.contains("unrecognized_keys"), "{extra}");
}

#[test]
fn validate_input_reports_the_legacy_error_codes_in_order() {
    let root = tempdir();
    let file = root.path().join("a.ts");
    write_file(&file, "x");
    let dir = root.path().join("nested");
    std::fs::create_dir(&dir).unwrap();
    let expand = |path: &str| PathBuf::from(path);
    let stat = |path: &std::path::Path| -> std::io::Result<FileKind> {
        if path == Path::new("missing.ts") {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "ENOENT"));
        }
        if path == Path::new("denied.ts") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "EACCES",
            ));
        }
        file_kind(path)
    };
    let good =
        json!({"operation":"hover","filePath":file.to_string_lossy(),"line":1,"character":1});
    assert!(validate_input(&good, expand, &stat).is_accept());

    // errorCode 3: the discriminated-union parse runs before any filesystem work.
    let bad = json!({"operation":"nope","filePath":file.to_string_lossy(),"line":1,"character":1});
    match validate_input(&bad, expand, &stat) {
        Validation::Reject {
            message,
            error_code,
        } => {
            assert_eq!(error_code, 3);
            assert!(message.starts_with("Invalid input: "), "{message}");
        }
        other => panic!("expected reject, got {other:?}"),
    }
    // errorCode 1: ENOENT names the *input* path, not the expanded one.
    let missing = json!({"operation":"hover","filePath":"missing.ts","line":1,"character":1});
    match validate_input(&missing, expand, &stat) {
        Validation::Reject {
            message,
            error_code,
        } => {
            assert_eq!(error_code, 1);
            assert_eq!(message, "File does not exist: missing.ts");
        }
        other => panic!("expected reject, got {other:?}"),
    }
    // errorCode 2: a directory is not a file.
    let is_dir =
        json!({"operation":"hover","filePath":dir.to_string_lossy(),"line":1,"character":1});
    match validate_input(&is_dir, expand, &stat) {
        Validation::Reject {
            message,
            error_code,
        } => {
            assert_eq!(error_code, 2);
            assert_eq!(
                message,
                format!("Path is not a file: {}", dir.to_string_lossy())
            );
        }
        other => panic!("expected reject, got {other:?}"),
    }
    // errorCode 4: any other stat failure carries the message.
    let denied = json!({"operation":"hover","filePath":"denied.ts","line":1,"character":1});
    match validate_input(&denied, expand, &stat) {
        Validation::Reject {
            message,
            error_code,
        } => {
            assert_eq!(error_code, 4);
            assert!(
                message.starts_with("Cannot access file: denied.ts. "),
                "{message}"
            );
        }
        other => panic!("expected reject, got {other:?}"),
    }
    // UNC short-circuits before the stat, so neither code 1 nor 4 can fire.
    let unc =
        json!({"operation":"hover","filePath":"\\\\server\\share\\a.ts","line":1,"character":1});
    assert!(validate_input(&unc, expand, &stat).is_accept());
}

// ============================================================================
// Operation → method/params
// ============================================================================

#[test]
fn every_operation_maps_to_its_method_and_zero_based_position() {
    // `is_windows` is pinned to `true` here so the URI half of these expectations
    // is a property of the port, not of the machine running the suite.
    let windows = true;
    let (method, params) = method_and_params("goToDefinition", "C:\\a\\b.ts", 10, 3, windows);
    assert_eq!(method, "textDocument/definition");
    assert_eq!(params["textDocument"]["uri"], "file:///C:/a/b.ts");
    assert_eq!(params["position"], json!({"line": 9, "character": 2}));

    let (method, params) = method_and_params("findReferences", "C:\\a\\b.ts", 1, 1, windows);
    assert_eq!(method, "textDocument/references");
    assert_eq!(params["context"], json!({"includeDeclaration": true}));
    assert_eq!(params["position"], json!({"line": 0, "character": 0}));

    let (method, params) = method_and_params("documentSymbol", "C:\\a\\b.ts", 2, 2, windows);
    assert_eq!(method, "textDocument/documentSymbol");
    assert_eq!(
        params,
        json!({"textDocument": {"uri": "file:///C:/a/b.ts"}}),
        "documentSymbol takes no position"
    );

    let (method, params) = method_and_params("workspaceSymbol", "C:\\a\\b.ts", 1, 1, windows);
    assert_eq!(method, "workspace/symbol");
    assert_eq!(
        params,
        json!({"query": ""}),
        "empty query returns all symbols"
    );

    for operation in ["prepareCallHierarchy", "incomingCalls", "outgoingCalls"] {
        let (method, _) = method_and_params(operation, "C:\\a\\b.ts", 1, 1, windows);
        assert_eq!(method, "textDocument/prepareCallHierarchy", "{operation}");
    }
    assert_eq!(
        method_and_params("goToImplementation", "C:\\a\\b.ts", 1, 1, windows).0,
        "textDocument/implementation"
    );
    assert_eq!(
        method_and_params("hover", "C:\\a\\b.ts", 1, 1, windows).0,
        "textDocument/hover"
    );
    // The POSIX side of the same mapping, so the flag is proven to be the switch
    // and not decoration.
    let (method, params) = method_and_params("hover", "/tmp/a.ts", 4, 5, false);
    assert_eq!(method, "textDocument/hover");
    assert_eq!(params["textDocument"]["uri"], "file:///tmp/a.ts");
    assert_eq!(params["position"], json!({"line": 3, "character": 4}));
}

// ============================================================================
// Formatters
// ============================================================================

#[test]
fn relative_path_matches_the_measured_win32_table() {
    // Every expectation printed by `.tmp-vim-probe/lsp-relative-case.ts`.
    // Comparison is case-insensitive but the output keeps the target's case:
    // relative() never rewrites the file's real name.
    assert_eq!(
        relative_path(
            "E:\\AGENT\\Codeness-Code-Main",
            "e:\\agent\\codeness-code-main\\src\\Tools.ts"
        ),
        "src\\Tools.ts"
    );
    // Different roots are not related at all — the target comes back unchanged,
    // which is what makes formatUri fall through to the absolute form.
    assert_eq!(
        relative_path("E:\\agent\\proj", "C:\\Windows\\notepad.exe"),
        "C:\\Windows\\notepad.exe"
    );
    assert_eq!(
        relative_path("E:\\agent\\proj", "C:\\WINDOWS\\Notepad.EXE"),
        "C:\\WINDOWS\\Notepad.EXE",
        "and still with the original case"
    );
    assert_eq!(
        relative_path("C:\\a", "\\\\server\\share\\x.ts"),
        "\\\\server\\share\\x.ts",
        "UNC and a drive are different roots"
    );
    assert_eq!(
        relative_path("C:\\a\\", "C:\\a\\b"),
        "b",
        "a trailing separator is noise"
    );
    assert_eq!(
        relative_path("C:\\a\\b", "C:\\a\\b"),
        "",
        "identical paths are empty, not `.`"
    );
    assert_eq!(
        relative_path("C:\\A", "C:\\a"),
        "",
        "case-only difference is the same dir"
    );
    // POSIX is case-sensitive, so `/Tmp` and `/tmp` really are siblings.
    assert_eq!(relative_path("/Tmp/x", "/tmp/y"), "../../tmp/y");
}

#[test]
fn format_uri_prefers_a_shorter_relative_path() {
    let cwd = "C:\\repo\\proj";
    // Inside cwd → relative, separators normalized to `/`.
    assert_eq!(
        format_uri(Some("file:///C:/repo/proj/src/a.ts"), Some(cwd)),
        "src/a.ts"
    );
    // Outside cwd on the same drive yields `..\..\..`, which is NOT short enough
    // to be used: measured `relative(cwd, 'C:\Windows\notepad.exe')` has the same
    // length as the absolute path, so the absolute form wins.
    assert_eq!(
        format_uri(Some("file:///C:/Windows/notepad.exe"), Some(cwd)),
        "C:/Windows/notepad.exe"
    );
    assert_eq!(format_uri(None, Some(cwd)), "<unknown location>");
    assert_eq!(
        format_uri(Some("file:///C:/a%20b/c.ts"), Some(cwd)),
        "C:/a b/c.ts"
    );
}

#[test]
fn definition_formatter_covers_link_single_and_multi_shapes() {
    let location = |uri: &str, line: i64, character: i64| {
        json!({"uri": uri, "range": {"start": {"line": line, "character": character},
                                      "end": {"line": line, "character": character}}})
    };
    assert!(format_go_to_definition_result(&Value::Null, None).starts_with("No definition found."));
    assert_eq!(
        format_go_to_definition_result(&location("file:///a.ts", 9, 2), None),
        "Defined in /a.ts:10:3"
    );
    // A LocationLink collapses onto targetUri/targetSelectionRange.
    let link = json!({"targetUri": "file:///b.ts",
                      "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                      "targetSelectionRange": {"start": {"line": 4, "character": 6}, "end": {"line": 4, "character": 9}}});
    assert_eq!(
        format_go_to_definition_result(&link, None),
        "Defined in /b.ts:5:7"
    );
    let array = json!([location("file:///a.ts", 0, 0), link]);
    assert_eq!(
        format_go_to_definition_result(&array, None),
        "Found 2 definitions:\n  /a.ts:1:1\n  /b.ts:5:7"
    );
    // An entry with no uri at all is filtered out of the count.
    let partial = json!([location("file:///a.ts", 0, 0), json!({"range": {}})]);
    assert_eq!(
        format_go_to_definition_result(&partial, None),
        "Defined in /a.ts:1:1"
    );
}

#[test]
fn references_formatter_groups_by_file_with_the_blank_line_lead() {
    let location = |uri: &str, line: i64| {
        json!({"uri": uri, "range": {"start": {"line": line, "character": line},
                                      "end": {"line": line, "character": line}}})
    };
    assert!(format_find_references_result(&json!([]), None).starts_with("No references found."));
    assert_eq!(
        format_find_references_result(&json!([location("file:///a.ts", 3)]), None),
        "Found 1 reference:\n  /a.ts:4:4"
    );
    let many = json!([
        location("file:///a.ts", 0),
        location("file:///b.ts", 1),
        location("file:///a.ts", 5),
    ]);
    assert_eq!(
        format_find_references_result(&many, None),
        "Found 3 references across 2 files:\n\n/a.ts:\n  Line 1:1\n  Line 6:6\n\n/b.ts:\n  Line 2:2"
    );
}

#[test]
fn hover_formatter_handles_every_markup_shape() {
    assert!(format_hover_result(&Value::Null, None).starts_with("No hover information"));
    assert_eq!(
        format_hover_result(&json!({"contents": "plain"}), None),
        "plain",
        "no range → the bare content"
    );
    assert_eq!(
        format_hover_result(
            &json!({"contents": {"kind": "markdown", "value": "**t**"},
                    "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 9}}}),
            None
        ),
        "Hover info at 3:5:\n\n**t**"
    );
    // MarkedString[] joins with a blank line.
    assert_eq!(
        format_hover_result(
            &json!({"contents": ["one", {"language": "ts", "value": "two"}]}),
            None
        ),
        "one\n\ntwo"
    );
}

#[test]
fn document_symbol_formatter_walks_the_hierarchy_or_delegates_to_flat() {
    let tree = json!([{
        "name": "Klass", "kind": 5, "detail": "<class>",
        "range": {"start": {"line": 9, "character": 0}, "end": {"line": 20, "character": 0}},
        "selectionRange": {"start": {"line": 9, "character": 6}, "end": {"line": 9, "character": 11}},
        "children": [{
            "name": "run", "kind": 6,
            "range": {"start": {"line": 11, "character": 2}, "end": {"line": 13, "character": 3}},
            "selectionRange": {"start": {"line": 11, "character": 2}, "end": {"line": 11, "character": 5}}
        }]
    }]);
    assert_eq!(
        format_document_symbol_result(&tree, None),
        "Document symbols:\nKlass (Class) <class> - Line 10\n  run (Method) - Line 12"
    );
    // SymbolInformation[] (flat, has `location`) delegates to the workspace one.
    let flat = json!([{
        "name": "fn", "kind": 12,
        "location": {"uri": "file:///a.ts", "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 2}}}
    }]);
    assert_eq!(
        format_document_symbol_result(&flat, None),
        "Found 1 symbol in workspace:\n\n/a.ts:\n  fn (Function) - Line 3"
    );
    assert!(
        format_document_symbol_result(&json!([]), None)
            .starts_with("No symbols found in document.")
    );
}

#[test]
fn workspace_symbol_formatter_groups_counts_and_carries_container() {
    let symbol = |name: &str, kind: i64, uri: &str, line: i64, container: Option<&str>| {
        let mut value = json!({"name": name, "kind": kind,
            "location": {"uri": uri, "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 1}}}});
        if let Some(container) = container {
            value["containerName"] = json!(container);
        }
        value
    };
    assert!(
        format_workspace_symbol_result(&json!([]), None)
            .starts_with("No symbols found in workspace.")
    );
    let one = json!([symbol("a", 12, "file:///x.ts", 0, None)]);
    assert_eq!(
        format_workspace_symbol_result(&one, None),
        "Found 1 symbol in workspace:\n\n/x.ts:\n  a (Function) - Line 1"
    );
    let many = json!([
        symbol("a", 12, "file:///x.ts", 0, Some("mod")),
        symbol("b", 13, "file:///y.ts", 4, None),
        symbol("c", 99, "file:///x.ts", 8, None),
        json!({"name": "broken", "kind": 12, "location": {}}),
    ]);
    assert_eq!(
        format_workspace_symbol_result(&many, None),
        "Found 3 symbols in workspace:\n\n/x.ts:\n  a (Function) - Line 1 in mod\n  c (Unknown) - Line 9\n\n/y.ts:\n  b (Variable) - Line 5"
    );
}

#[test]
fn call_hierarchy_formatters_cover_every_branch() {
    let item = |name: &str, uri: Option<&str>, line: i64, detail: Option<&str>| {
        let mut value = json!({"name": name, "kind": 12,
            "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 2}}});
        if let Some(uri) = uri {
            value["uri"] = json!(uri);
        }
        if let Some(detail) = detail {
            value["detail"] = json!(detail);
        }
        value
    };
    assert_eq!(
        format_prepare_call_hierarchy_result(&json!([]), None),
        "No call hierarchy item found at this position"
    );
    assert_eq!(
        format_prepare_call_hierarchy_result(
            &json!([item("f", Some("file:///a.ts"), 3, None)]),
            None
        ),
        "Call hierarchy item: f (Function) - /a.ts:4"
    );
    assert_eq!(
        format_prepare_call_hierarchy_result(
            &json!([
                item("f", Some("file:///a.ts"), 3, Some("src")),
                item("g", None, 0, None)
            ]),
            None
        ),
        "Found 2 call hierarchy items:\n  f (Function) - /a.ts:4 [src]\n  g (Function) - <unknown location>"
    );

    let incoming = json!([{
        "from": item("caller", Some("file:///a.ts"), 1, None),
        "fromRanges": [
            {"start": {"line": 2, "character": 3}, "end": {"line": 2, "character": 4}},
            {"start": {"line": 7, "character": 0}, "end": {"line": 7, "character": 1}}
        ]
    }, {
        "from": item("caller", Some("file:///a.ts"), 5, None)
    }]);
    assert_eq!(
        format_incoming_calls_result(&incoming, None),
        "Found 2 incoming calls:\n\n/a.ts:\n  caller (Function) - Line 2 [calls at: 3:4, 8:1]\n  caller (Function) - Line 6"
    );
    assert_eq!(
        format_incoming_calls_result(&json!([]), None),
        "No incoming calls found (nothing calls this function)"
    );
    // A call whose `from` is missing is skipped in the grouping, so only the
    // header survives. `plural(1, 'call')` is `'call'`, so the count is singular.
    assert_eq!(
        format_incoming_calls_result(&json!([{"fromRanges": []}]), None),
        "Found 1 incoming call:"
    );

    let outgoing = json!([{
        "to": item("callee", Some("file:///b.ts"), 9, None),
        "fromRanges": [{"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}]
    }]);
    assert_eq!(
        format_outgoing_calls_result(&outgoing, None),
        "Found 1 outgoing call:\n\n/b.ts:\n  callee (Function) - Line 10 [called from: 2:3]"
    );
    assert_eq!(
        format_outgoing_calls_result(&Value::Null, None),
        "No outgoing calls found (this function calls nothing)"
    );
}

#[test]
fn result_counts_match_legacy_format_result() {
    let location = |uri: &str| json!({"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}});
    let counts = |formatted: FormattedResult| (formatted.result_count, formatted.file_count);

    assert_eq!(
        counts(format_result(
            "goToDefinition",
            &json!([location("file:///a.ts"), location("file:///b.ts")]),
            "C:\\r"
        )),
        (2, 2)
    );
    // The same file twice is one file.
    assert_eq!(
        counts(format_result(
            "goToDefinition",
            &json!([location("file:///a.ts"), location("file:///a.ts")]),
            "C:\\r"
        )),
        (2, 1)
    );
    assert_eq!(
        counts(format_result(
            "findReferences",
            &json!([location("file:///a.ts")]),
            "C:\\r"
        )),
        (1, 1)
    );
    assert_eq!(
        counts(format_result("hover", &json!({"contents": "x"}), "C:\\r")),
        (1, 1)
    );
    assert_eq!(
        counts(format_result("hover", &Value::Null, "C:\\r")),
        (0, 0)
    );
    // Nested DocumentSymbols count their children; fileCount stays 1.
    let tree = json!([{
        "name": "A", "kind": 5,
        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 0}},
        "children": [
            {"name": "b", "kind": 6, "range": {"start": {"line": 1, "character": 0}, "end": {"line": 2, "character": 0}}},
            {"name": "c", "kind": 6, "range": {"start": {"line": 3, "character": 0}, "end": {"line": 4, "character": 0}},
             "children": [{"name": "d", "kind": 6, "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 0}}}]}
        ]
    }]);
    assert_eq!(
        counts(format_result("documentSymbol", &tree, "C:\\r")),
        (4, 1)
    );
    let flat_symbol = json!([{
        "name": "A", "kind": 5,
        "location": {"uri": "file:///a.ts", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}}
    }]);
    assert_eq!(
        counts(format_result("documentSymbol", &flat_symbol, "C:\\r")),
        (1, 1)
    );
    assert_eq!(
        counts(format_result(
            "workspaceSymbol",
            &json!([{"name":"a","kind":12,"location":{"uri":"file:///a.ts","range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}}}]),
            "C:\\r"
        )),
        (1, 1)
    );
    assert_eq!(
        counts(format_result(
            "prepareCallHierarchy",
            &json!([{"name":"a","kind":12,"uri":"file:///a.ts","range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}},
                                                              {"name":"b","kind":12,"uri":"file:///a.ts","range":{"start":{"line":1,"character":0},"end":{"line":1,"character":0}}}]),
            "C:\\r"
        )),
        (2, 1)
    );
    assert_eq!(
        counts(format_result(
            "incomingCalls",
            &json!([{"from":{"name":"a","kind":12,"uri":"file:///a.ts","range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}}}]),
            "C:\\r"
        )),
        (1, 1)
    );
    assert_eq!(
        counts(format_result("outgoingCalls", &json!([]), "C:\\r")),
        (0, 0)
    );
}

// ============================================================================
// gitignore filter (injected `git check-ignore`)
// ============================================================================

#[test]
fn gitignored_locations_are_dropped_and_batching_is_preserved() {
    let location = |uri: &str| json!({"uri": uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}});
    let items = vec![
        location("file:///C:/repo/src/a.ts"),
        location("file:///C:/repo/node_modules/b.ts"),
        json!({"range": {}}),
    ];
    let batches: std::cell::RefCell<Vec<Vec<String>>> = std::cell::RefCell::new(Vec::new());
    let cwd = PathBuf::from("C:\\repo");
    let check_ignore = |batch: &[String], _cwd: &Path| -> Option<Vec<String>> {
        batches.borrow_mut().push(batch.to_vec());
        Some(
            batch
                .iter()
                .filter(|path| path.contains("node_modules"))
                .cloned()
                .collect(),
        )
    };
    let context = CallContext {
        cwd: &cwd,
        is_windows: true,
        expand: &|path: &str| PathBuf::from(path),
        check_ignore: &check_ignore,
    };
    let filtered = filter_git_ignored(&items, "findReferences", &context).unwrap();
    // The location with no URI is kept; the ignored one is dropped.
    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0], items[0]);
    assert_eq!(filtered[1], items[2]);
    assert_eq!(
        batches.borrow().len(),
        1,
        "one batch under the 50-path limit"
    );
    assert_eq!(
        batches.borrow()[0],
        vec![
            "C:/repo/src/a.ts".to_string(),
            "C:/repo/node_modules/b.ts".to_string()
        ],
        "paths come from the loose URI conversion"
    );

    // workspaceSymbol reads `location.uri` instead.
    let symbols = vec![
        json!({"name":"a","kind":12,"location":{"uri":"file:///C:/repo/node_modules/c.ts","range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}}}),
    ];
    let filtered = filter_git_ignored(&symbols, "workspaceSymbol", &context).unwrap();
    assert!(filtered.is_empty(), "the only symbol was ignored");

    // Exit code != 0 (None) means nothing is ignored, so everything survives.
    let context_none = CallContext {
        cwd: &cwd,
        is_windows: true,
        expand: &|path: &str| PathBuf::from(path),
        check_ignore: &|_batch: &[String], _cwd: &Path| None,
    };
    assert_eq!(
        filter_git_ignored(&items, "findReferences", &context_none)
            .unwrap()
            .len(),
        3
    );
    // More than 50 unique paths split into batches.
    let many: Vec<Value> = (0..51)
        .map(|index| location(&format!("file:///C:/repo/f{index}.ts")))
        .collect();
    let batch_sizes: std::cell::RefCell<Vec<usize>> = std::cell::RefCell::new(Vec::new());
    let counting = CallContext {
        cwd: &cwd,
        is_windows: true,
        expand: &|path: &str| PathBuf::from(path),
        check_ignore: &|batch: &[String], _cwd: &Path| {
            batch_sizes.borrow_mut().push(batch.len());
            Some(Vec::new())
        },
    };
    filter_git_ignored(&many, "findReferences", &counting).unwrap();
    assert_eq!(
        batch_sizes.borrow().clone(),
        vec![50, 1],
        "BATCH_SIZE is 50"
    );
}

// ============================================================================
// The manager-side bookkeeping
// ============================================================================

#[test]
fn extension_routing_takes_the_first_registered_server() {
    let root = tempdir();
    let mut first = config("one", &[".ts"]);
    first
        .extension_to_language
        .insert(".tsx".into(), "typescriptreact".into());
    let second = config("two", &[".ts"]);
    let (pool, failures) = LspServerPool::new(
        &[("one".into(), first), ("two".into(), second)],
        root.path(),
        None,
    );
    assert!(failures.is_empty());
    assert_eq!(pool.server_count(), 2);
    // Case-insensitive, and the dot matters.
    assert_eq!(pool.server_name_for_file("C:\\x\\A.TS"), Some("one"));
    assert_eq!(pool.server_name_for_file("c.tsx"), Some("one"));
    assert_eq!(
        pool.server_name_for_file("c.ts"),
        Some("one"),
        "two servers claim `.ts`; the first registered wins"
    );
    assert_eq!(
        pool.servers_for_extension(".ts"),
        Some(&["one".to_string(), "two".to_string()][..])
    );
    // An unrouted extension has no server, which is the tool's "no server available".
    assert_eq!(pool.server_name_for_file("Makefile"), None);
    assert_eq!(
        pool.server_name_for_file(".gitignore"),
        None,
        "a dotfile has no extension"
    );
    // All servers idle: connected (nothing is in `error`).
    assert!(pool.is_lsp_connected());
}

#[test]
fn a_relative_and_an_absolute_path_are_the_same_open_file() {
    // `path.resolve` before `pathToFileURL` is what makes `a.ts` and
    // `<root>/a.ts` one entry. Without it the tool would send two didOpens.
    let root = tempdir();
    let (pool, _) = LspServerPool::new(&[], root.path(), None);
    let absolute = root.path().join("a.ts").to_string_lossy().into_owned();
    assert_eq!(pool.file_uri("a.ts"), pool.file_uri(&absolute));
    assert_eq!(pool.resolve_path("a.ts"), absolute);
    assert_eq!(
        pool.resolve_path(&absolute),
        absolute,
        "an absolute path is left alone"
    );
}

#[test]
fn a_bad_config_is_reported_and_skipped_without_aborting_init() {
    let root = tempdir();
    let good = config("ok", &[".ts"]);
    let bad = config("has spaces", &[".ts"]);
    let (pool, failures) = LspServerPool::new(
        &[("good".into(), good), ("bad".into(), bad)],
        root.path(),
        None,
    );
    assert_eq!(pool.server_count(), 1);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "bad");
    assert!(failures[0].1.contains("Command should not contain spaces"));
}

#[test]
fn empty_pool_is_never_connected() {
    let root = tempdir();
    let (pool, _) = LspServerPool::new(&[], root.path(), None);
    assert_eq!(pool.server_count(), 0);
    assert!(
        !pool.is_lsp_connected(),
        "manager.ts:105 returns false for 0 servers"
    );
}

#[test]
fn request_before_start_says_the_server_is_stopped() {
    let root = tempdir();
    let (mut pool, _) = LspServerPool::new(
        &[(
            "ts".into(),
            config("definitely-not-a-real-lsp-binary", &[".ts"]),
        )],
        root.path(),
        None,
    );
    // Route directly to the instance so the spawn is skipped: an unstarted
    // instance must produce legacy's health message, not a spawn error.
    let error = pool
        .servers
        .get_mut(0)
        .unwrap()
        .send_request("textDocument/hover", &json!({}))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error, "Cannot send request to LSP server 'ts': server is stopped",
        "LSPServerInstance.ts:357-360 verbatim"
    );
}

// ============================================================================
// The fake stdio language server: the wire sequence
// ============================================================================

/// A python LSP server that records every inbound frame to `log_path` (one JSON
/// object per line) and answers the handful of methods the client drives.
///
/// It is inline rather than a file under `tests/` because the harness is the
/// in-process `LspClient`, not the CLI: the tests below spawn it directly, so
/// there is no black-box entrypoint to share a fixture with. The crash, timeout
/// and call-hierarchy fakes further down follow this shape byte for byte.
const FAKE_SERVER: &str = r#"
import json, sys

log_path = sys.argv[1]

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
            'capabilities': {'definitionProvider': True, 'hoverProvider': True},
            'serverInfo': {'name': 'fake', 'version': '0'}}})
    elif method == 'textDocument/didOpen':
        write_message({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics', 'params': {
            'uri': message['params']['textDocument']['uri'],
            'diagnostics': [{'message': 'fake error', 'severity': 1,
                             'range': {'start': {'line': 0, 'character': 0},
                                       'end': {'line': 0, 'character': 1}},
                             'source': 'fake', 'code': 42}]}})
    elif method == 'textDocument/definition':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': [
            {'uri': 'file:///fake/target.ts',
             'range': {'start': {'line': 9, 'character': 2},
                       'end': {'line': 9, 'character': 8}}}]})
    elif method == 'shutdown':
        # Do NOT exit here: the client writes `exit` after this reply, and if this
        # process is gone by then the pipe write is lost. Record and keep reading.
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif method == 'exit':
        break
    elif 'id' in message:
        write_message({'jsonrpc': '2.0', 'id': message['id'],
                       'error': {'code': -32601, 'message': 'method not found: ' + str(method)}})
"#;

struct FakeServer {
    root: tempfile::TempDir,
    log_path: PathBuf,
}

impl FakeServer {
    fn new() -> Self {
        let root = tempdir();
        let script = root.path().join("fake_lsp.py");
        write_file(&script, FAKE_SERVER);
        let log_path = root.path().join("frames.log");
        FakeServer { root, log_path }
    }

    fn config(&self) -> LspServerConfig {
        let script = self.root.path().join("fake_lsp.py");
        LspServerConfig {
            command: "python".to_string(),
            args: Some(vec![
                script.to_string_lossy().into_owned(),
                self.log_path.to_string_lossy().into_owned(),
            ]),
            extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
            transport: "stdio".to_string(),
            ..LspServerConfig::default()
        }
    }

    fn frames(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(&self.log_path).unwrap_or_default();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("recorded frame is JSON"))
            .collect()
    }
}

#[test]
fn client_runs_the_initialize_initialized_didopen_sequence_against_a_real_server() {
    let server = FakeServer::new();
    let root = tempdir();
    let registry = Arc::new(Mutex::new(LspDiagnosticRegistry::new()));
    let mut client = LspClient::start(
        "fake",
        &server.config(),
        root.path(),
        Some(Arc::clone(&registry)),
    )
    .expect("the fake server should start and initialize")
    .with_read_timeout(Duration::from_secs(30));
    assert!(client.is_initialized());
    assert_eq!(
        client
            .capabilities()
            .and_then(|value| value.get("definitionProvider"))
            .and_then(Value::as_bool),
        Some(true),
        "the initialize result's capabilities are kept"
    );

    let file_uri = "file:///fake/target.ts";
    client
        .send_notification(
            "textDocument/didOpen",
            &json!({"textDocument": {"uri": file_uri, "languageId": "typescript", "version": 1, "text": "x"}}),
        )
        .unwrap();
    let result = client
        .send_request(
            "textDocument/definition",
            &json!({"textDocument": {"uri": file_uri}, "position": {"line": 0, "character": 6}}),
        )
        .expect("definition request should succeed");
    assert_eq!(
        result[0]["range"]["start"]["line"],
        json!(9),
        "the server's Location[] comes back verbatim"
    );

    let frames = server.frames();
    let methods: Vec<&str> = frames
        .iter()
        .map(|frame| {
            frame
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("<response>")
        })
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/definition"
        ],
        "exactly the legacy client's outbound order: {frames:#?}"
    );

    // The initialize frame's shape, not just its name.
    let initialize = &frames[0];
    assert_eq!(initialize["jsonrpc"], "2.0");
    assert_eq!(
        initialize["id"],
        json!(0),
        "vscode-jsonrpc starts request ids at 0"
    );
    assert!(
        initialize["params"].get("processId").is_some(),
        "processId is sent"
    );
    assert_eq!(
        initialize["params"]["capabilities"]["textDocument"]["publishDiagnostics"]["tagSupport"]["valueSet"],
        json!([1, 2]),
        "the declared client capabilities reach the server"
    );
    assert_eq!(
        initialize["params"]["capabilities"]["workspace"]["configuration"],
        json!(false),
        "configuration support is deliberately NOT claimed"
    );
    assert!(
        initialize["params"].get("rootUri").is_some()
            && initialize["params"].get("rootPath").is_some(),
        "the deprecated pair is still sent for servers that need it"
    );
    // An object's key order is the order it was sent in; `Json` keeps it, and the
    // recorded frame is re-parsed as a Value here, so assert membership only.
    let initialized = &frames[1];
    assert_eq!(
        initialized.get("id"),
        None,
        "`initialized` is a notification, so it carries no id"
    );
    assert_eq!(initialized["params"], json!({}));
    assert_eq!(
        frames[2]["params"]["textDocument"]["languageId"], "typescript",
        "didOpen carries the mapped language id"
    );

    // The push that arrived during didOpen went through lsp_diagnostics.
    {
        let mut registry_guard = registry.lock().unwrap();
        let delivered = registry_guard.check_for_diagnostics();
        assert_eq!(delivered.len(), 1, "the pushed diagnostic was registered");
        assert_eq!(delivered[0].server_name, "fake");
        assert_eq!(delivered[0].files.len(), 1);
        assert_eq!(
            delivered[0].files[0].diagnostics[0].severity,
            Severity::Error
        );
        assert_eq!(
            delivered[0].files[0].diagnostics[0].code.as_deref(),
            Some("42"),
            "a numeric LSP code is stringified"
        );
        // The server sends a POSIX-shaped URI (`file:///fake/...`). On a Windows
        // host `fileURLToPath` rejects that and passiveFeedback keeps the original
        // text; on a POSIX host it resolves to `/fake/target.ts`. Both are asserted
        // explicitly so the expectation does not depend on where CI runs.
        let expected = if cfg!(windows) {
            "file:///fake/target.ts"
        } else {
            "/fake/target.ts"
        };
        assert_eq!(delivered[0].files[0].uri, expected);
    }

    client.stop().unwrap();
    let frames = server.frames();
    let tail: Vec<&str> = frames
        .iter()
        .skip(4)
        .map(|frame| {
            frame
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("<response>")
        })
        .collect();
    assert_eq!(tail, vec!["shutdown", "exit"], "stop() shakes hands");
}

#[test]
fn a_server_error_becomes_the_legacy_request_failure_text() {
    let server = FakeServer::new();
    let root = tempdir();
    let mut client = LspClient::start("fake", &server.config(), root.path(), None)
        .expect("fake server should start")
        .with_read_timeout(Duration::from_secs(30));
    // `textDocument/hover` is unhandled by the fake, which answers -32601.
    let error = client
        .send_request("textDocument/hover", &json!({}))
        .expect_err("the fake rejects this method");
    assert_eq!(error.code, Some(-32601));
    assert!(
        error.message.contains("method not found"),
        "{}",
        error.message
    );
}

#[test]
fn content_modified_retries_then_wraps_the_failure() {
    // A server that always answers -32801 must exhaust the ladder and report
    // legacy's wrapper text. Scripted inline so the retry path is exercised on a
    // real pipe rather than a mock.
    let root = tempdir();
    let script = root.path().join("always_modified.py");
    write_file(
        &script,
        r#"
import json, sys
def read(stream):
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
    return json.loads(stream.read(int(headers['content-length'])).decode('utf-8'))
def write(payload):
    body = json.dumps(payload).encode('utf-8')
    sys.stdout.buffer.write(b'Content-Length: ' + str(len(body)).encode('ascii') + b'\r\n\r\n' + body)
    sys.stdout.buffer.flush()
stdin = sys.stdin.buffer
while True:
    message = read(stdin)
    if message is None:
        break
    method = message.get('method')
    if method == 'initialize':
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': {'capabilities': {}}})
    elif 'id' in message:
        write({'jsonrpc': '2.0', 'id': message['id'], 'error': {'code': -32801, 'message': 'ContentModified'}})
"#,
    );
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![script.to_string_lossy().into_owned()]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    let mut instance = LspServerInstance::new("flaky", config, root.path()).with_test_timing();
    instance.start(None).unwrap();
    assert!(instance.is_healthy());
    let error = instance
        .send_request("textDocument/hover", &json!({}))
        .expect_err("every attempt gets ContentModified");
    assert_eq!(
        error.to_string(),
        "LSP request 'textDocument/hover' failed for server 'flaky': ContentModified",
        "LSPServerInstance.ts:405-407 wrapper"
    );
    // Legacy's `stop()` sends `shutdown`, and this server answers everything with
    // ContentModified, so the handshake fails; cleanup still runs and the error is
    // re-thrown afterwards (`LSPClient.ts:379-444`).
    let stop_error = instance
        .stop()
        .expect_err("shutdown must fail against an always-ContentModified server");
    assert!(
        stop_error.to_string().contains("ContentModified"),
        "{stop_error}"
    );
    assert_eq!(
        instance.state(),
        ServerState::Error,
        "LSPServerInstance.ts:285 — a failed stop lands on 'error', not 'stopped'"
    );
    assert!(
        !instance.is_healthy(),
        "an errored server can never answer another request"
    );
}

#[test]
fn the_pool_drives_open_file_then_a_request_end_to_end() {
    let server = FakeServer::new();
    let root = tempdir();
    let registry = Arc::new(Mutex::new(LspDiagnosticRegistry::new()));
    let (pool, failures) = LspServerPool::new(
        &[("fake".to_string(), server.config())],
        root.path(),
        Some(Arc::clone(&registry)),
    );
    assert!(failures.is_empty());
    let pool = &mut pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "const x = 1\n");
    let path = file.to_string_lossy().into_owned();

    assert!(!pool.is_file_open(&path));
    pool.open_file(&path, "const x = 1\n").unwrap();
    assert!(pool.is_file_open(&path), "didOpen is tracked by URI");
    assert_eq!(pool.state_of("fake"), Some(ServerState::Running));

    let result = pool
        .send_request(
            &path,
            "textDocument/definition",
            &json!({"textDocument": {"uri": pool.file_uri(&path)}, "position": {"line": 0, "character": 6}}),
        )
        .unwrap()
        .expect("the fake serves .ts");
    assert_eq!(result[0]["uri"], "file:///fake/target.ts");

    // A second open of the same file is skipped, so didOpen is sent exactly once.
    pool.open_file(&path, "const x = 2\n").unwrap();
    let did_open_count = server
        .frames()
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("textDocument/didOpen"))
        .count();
    assert_eq!(
        did_open_count, 1,
        "openedFiles short-circuits the second didOpen"
    );
    // An unrouted file type is `undefined`, not an error.
    assert!(
        pool.send_request("C:\\x\\readme.md", "textDocument/hover", &json!({}))
            .unwrap()
            .is_none()
    );
    pool.shutdown().unwrap();
    assert_eq!(pool.server_count(), 0, "shutdown clears the table");
}

#[test]
fn pushed_diagnostics_land_in_the_lsp_diagnostics_registry() {
    // The parked module is the destination; this asserts the shape it received.
    let server = FakeServer::new();
    let root = tempdir();
    let registry = Arc::new(Mutex::new(LspDiagnosticRegistry::new()));
    let mut client = LspClient::start(
        "fake",
        &server.config(),
        root.path(),
        Some(Arc::clone(&registry)),
    )
    .unwrap()
    .with_read_timeout(Duration::from_secs(30));
    client
        .send_notification(
            "textDocument/didOpen",
            &json!({"textDocument": {"uri": "file:///fake/a.ts", "languageId": "typescript", "version": 1, "text": "x"}}),
        )
        .unwrap();
    // Force the push to be read by making one more round trip.
    client
        .send_request(
            "textDocument/definition",
            &json!({"textDocument": {"uri": "file:///fake/a.ts"}}),
        )
        .unwrap();
    let files: Vec<crate::lsp_diagnostics::DiagnosticFile> = {
        let mut guard = registry.lock().unwrap();
        guard
            .check_for_diagnostics()
            .first()
            .map(|result| result.files.clone())
            .unwrap_or_default()
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].diagnostics[0].message, "fake error");
    assert_eq!(files[0].diagnostics[0].source.as_deref(), Some("fake"));
    client.stop().unwrap();
}

// ============================================================================
// The tool's call path
// ============================================================================

fn context_for<'a>(
    cwd: &'a PathBuf,
    expand: &'a dyn Fn(&str) -> PathBuf,
    check_ignore: &'a dyn Fn(&[String], &Path) -> Option<Vec<String>>,
) -> CallContext<'a> {
    CallContext {
        cwd,
        is_windows: cfg!(windows),
        expand,
        check_ignore,
    }
}

#[test]
fn call_without_a_pool_reports_the_startup_message() {
    let cwd = PathBuf::from("C:\\repo");
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| None;
    let context = context_for(&cwd, &expand, &check_ignore);
    let output = call(
        None,
        &json!({"operation":"hover","filePath":"C:\\repo\\a.ts","line":1,"character":1}),
        &context,
    )
    .unwrap();
    assert_eq!(
        output.result,
        "LSP server manager not initialized. This may indicate a startup issue."
    );
    assert_eq!(output.operation, "hover");
    assert_eq!(
        output.file_path, "C:\\repo\\a.ts",
        "the output echoes the *input* path"
    );
    assert_eq!(
        output.result_count, None,
        "the early return omits the counts"
    );
    assert_eq!(output.to_json()["resultCount"], Value::Null);
}

#[test]
fn an_unrouted_file_type_is_not_an_error() {
    let server = FakeServer::new();
    let root = tempdir();
    let workspace = tempdir();
    // `let x = &mut temp…` extends the temporary to the end of the block, which
    // keeps the pool borrow alive across `call` with no redundant `mut`.
    let pool = &mut LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None)
        .0
        .with_test_timing();
    let file = workspace.path().join("notes.md");
    write_file(&file, "hello");
    let cwd = workspace.path().to_path_buf();
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| None;
    let context = context_for(&cwd, &expand, &check_ignore);
    let output = call(
        Some(pool),
        &json!({"operation":"hover","filePath":file.to_string_lossy(),"line":1,"character":1}),
        &context,
    )
    .unwrap();
    assert_eq!(
        output.result, "No LSP server available for file type: .md",
        "extname is lowercased with its dot, as path.extname yields"
    );
    assert_eq!(output.result_count, None);
}

#[test]
fn a_missing_file_surfaces_the_legacy_error_output() {
    let server = FakeServer::new();
    let root = tempdir();
    let pool = &mut LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None)
        .0
        .with_test_timing();
    let cwd = root.path().to_path_buf();
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| None;
    let context = context_for(&cwd, &expand, &check_ignore);
    let missing = root.path().join("gone.ts").to_string_lossy().into_owned();
    let output = call(
        Some(pool),
        &json!({"operation":"hover","filePath":missing,"line":1,"character":1}),
        &context,
    )
    .unwrap();
    assert!(
        output.result.starts_with("Error performing hover: "),
        "{}",
        output.result
    );
    assert!(
        output.result.contains("no such file or directory"),
        "{}",
        output.result
    );
    assert_eq!(output.result_count, None);
}

#[test]
fn a_file_over_the_size_cap_is_never_sent() {
    let server = FakeServer::new();
    let root = tempdir();
    let pool = &mut LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None)
        .0
        .with_test_timing();
    // Sparse files keep the test off the disk: only the length matters here.
    let file = root.path().join("big.ts");
    let handle = std::fs::File::create(&file).unwrap();
    handle.set_len(MAX_LSP_FILE_SIZE_BYTES + 1_000_000).unwrap();
    let cwd = root.path().to_path_buf();
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| None;
    let context = context_for(&cwd, &expand, &check_ignore);
    let output = call(
        Some(pool),
        &json!({"operation":"hover","filePath":file.to_string_lossy(),"line":1,"character":1}),
        &context,
    )
    .unwrap();
    assert_eq!(
        output.result, "File too large for LSP analysis (11MB exceeds 10MB limit)",
        "Math.ceil(size / 1_000_000)"
    );
    assert!(
        !pool.is_file_open(&file.to_string_lossy()),
        "no didOpen was sent"
    );
}

#[test]
fn the_full_tool_path_formats_a_server_response() {
    let server = FakeServer::new();
    let root = tempdir();
    let pool = &mut LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None)
        .0
        .with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "const x = 1\n");
    let cwd = root.path().to_path_buf();
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| Some(Vec::new());
    let context = context_for(&cwd, &expand, &check_ignore);
    let content = execute(
        Some(pool),
        &json!({"operation":"goToDefinition","filePath":file.to_string_lossy(),"line":1,"character":7}),
        &context,
    )
    .unwrap();
    assert_eq!(
        content, "Defined in /fake/target.ts:10:3",
        "mapToolResultToToolResultBlockParam yields output.result"
    );
}

#[test]
fn execute_rejects_an_invalid_input_before_touching_the_pool() {
    let cwd = PathBuf::from("C:\\repo");
    let expand = |path: &str| PathBuf::from(path);
    let check_ignore = |_batch: &[String], _cwd: &Path| None;
    let context = context_for(&cwd, &expand, &check_ignore);
    let error = execute(
        None,
        &json!({"operation":"bogus","filePath":"C:\\repo\\a.ts","line":1,"character":1}),
        &context,
    )
    .expect_err("validateInput rejects first");
    assert!(error.to_string().starts_with("Invalid input: "), "{error}");
}

// ============================================================================
// The file-sync notifications the manager exposes
// ============================================================================

/// A pool over a recording fake, with test timings applied.
fn synced_pool(server: &FakeServer, workspace: &Path) -> LspServerPool {
    let (pool, failures) =
        LspServerPool::new(&[("fake".to_string(), server.config())], workspace, None);
    assert!(failures.is_empty());
    pool.with_test_timing()
}

fn recorded_methods(server: &FakeServer) -> Vec<String> {
    server
        .frames()
        .iter()
        .filter_map(|frame| {
            frame
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[test]
fn did_change_did_save_and_did_close_follow_the_manager_payloads() {
    let server = FakeServer::new();
    let workspace = tempdir();
    let pool = &mut synced_pool(&server, workspace.path());
    let path = workspace
        .path()
        .join("target.ts")
        .to_string_lossy()
        .into_owned();

    pool.open_file(&path, "const x = 1\n").unwrap();
    pool.change_file(&path, "const x = 2\n").unwrap();
    pool.save_file(&path).unwrap();
    pool.close_file(&path).unwrap();
    assert!(!pool.is_file_open(&path), "closeFile un-tracks the file");
    // Reopening after a close sends didOpen again rather than didChange.
    pool.open_file(&path, "const x = 3\n").unwrap();
    // Every call above is a notification, so none of them waited for the server.
    // One round trip is what proves the child has consumed them all before the
    // log is read — the server processes frames serially, so a reply means the
    // queue ahead of it drained. Without this the assertion races python's I/O.
    pool.send_request(&path, "textDocument/definition", &json!({}))
        .unwrap()
        .expect("the fake serves .ts");

    let methods = recorded_methods(&server);
    assert_eq!(
        methods,
        vec![
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/didChange",
            "textDocument/didSave",
            "textDocument/didClose",
            "textDocument/didOpen",
            "textDocument/definition",
        ],
        "the sync sequence the manager sends"
    );
    let frames = server.frames();
    let change = frames
        .iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("textDocument/didChange"))
        .expect("didChange recorded");
    assert_eq!(
        change["params"]["contentChanges"],
        json!([{"text": "const x = 2\n"}]),
        "full-text change, version 1, matching changeFile()"
    );
    assert_eq!(change["params"]["textDocument"]["version"], json!(1));
    let save = frames
        .iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("textDocument/didSave"))
        .expect("didSave recorded");
    assert!(
        save["params"]["textDocument"].get("languageId").is_none(),
        "didSave carries only the uri"
    );
}

#[test]
fn save_and_close_on_an_unrunning_server_are_no_ops() {
    let server = FakeServer::new();
    let workspace = tempdir();
    let pool = &mut synced_pool(&server, workspace.path());
    // Never started: `saveFile`/`closeFile` check `state !== 'running'` and return.
    pool.save_file("C:\\x\\a.ts").unwrap();
    pool.close_file("C:\\x\\a.ts").unwrap();
    let methods = recorded_methods(&server);
    assert!(
        methods.is_empty(),
        "nothing is spoken to a server that was never started: {methods:?}"
    );
    // changeFile on an unrouted type also degrades to openFile, which finds no
    // server and so sends nothing rather than erroring.
    pool.change_file("C:\\x\\readme.md", "hello").unwrap();
    assert!(recorded_methods(&server).is_empty());
}

// ============================================================================
// The declared surface the pool builder needs
// ============================================================================

#[test]
fn the_identity_constants_match_the_legacy_flags() {
    // `shouldDefer`, `isReadOnly`, `isConcurrencySafe`, `maxResultSizeChars` and
    // the size guard are the facts `tools/mod.rs` folds into its own tables.
    assert!(SHOULD_DEFER);
    assert!(IS_READ_ONLY);
    assert!(IS_CONCURRENCY_SAFE);
    assert_eq!(MAX_RESULT_SIZE_CHARS, 100_000);
    assert_eq!(MAX_LSP_FILE_SIZE_BYTES, 10_000_000);
    assert_eq!(LSP_TOOL_NAME, "LSP");
    assert_eq!(LSP_OPERATIONS.len(), 9);
    assert_eq!(LSP_OPERATIONS[0], "goToDefinition");
    assert_eq!(LSP_OPERATIONS[8], "outgoingCalls");
    for operation in LSP_OPERATIONS {
        assert!(is_valid_lsp_operation(operation), "{operation}");
    }
    assert!(!is_valid_lsp_operation("rename"));
    assert!(!is_valid_lsp_operation(""));
}

#[test]
fn the_wire_flags_are_read_from_the_process_environment() {
    {
        let _env = crate::env_guard::EnvGuard::remove("CLAUDE_CODE_SIMPLE");
        assert!(!bare_mode_from_env(), "bare mode is off unless asked for");
    }
    {
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_SIMPLE", "1"),
            ("ENABLE_LSP_TOOL", "off"),
        ]);
        assert!(bare_mode_from_env(), "CLAUDE_CODE_SIMPLE=1 is bare");
        assert!(!enabled_from_env(), "'off' is not truthy");
    }
    {
        let _env = crate::env_guard::EnvGuard::set("ENABLE_LSP_TOOL", "YES");
        assert!(enabled_from_env(), "YES is truthy");
    }
}

#[test]
fn an_instance_reports_the_state_and_error_the_manager_would_surface() {
    let root = tempdir();
    let mut instance = LspServerInstance::new(
        "idle",
        config("definitely-not-a-real-lsp-binary", &[".ts"]),
        root.path(),
    );
    assert_eq!(instance.state(), ServerState::Stopped);
    assert_eq!(instance.restart_count(), 0);
    assert_eq!(instance.last_error(), None);
    assert!(instance.capabilities().is_none(), "no handshake yet");
    // `restart()` on a command that cannot spawn must fail through both legs and
    // leave the instance in `error`, which is what `is_lsp_connected()` reads.
    let error = instance
        .restart(None)
        .expect_err("a nonexistent binary cannot restart");
    assert!(
        error
            .to_string()
            .starts_with("Failed to start LSP server 'idle' during restart"),
        "{error}"
    );
    assert_eq!(
        instance.restart_count(),
        1,
        "the attempt is counted either way"
    );
    assert_eq!(instance.state(), ServerState::Error);
    assert!(instance.last_error().is_some(), "the failure is recorded");
    assert!(
        !instance.is_healthy(),
        "an errored instance backs isLspConnected()=false"
    );
}

#[test]
fn a_restart_beyond_the_cap_names_the_limit() {
    let root = tempdir();
    let mut instance = LspServerInstance::new(
        "capped",
        LspServerConfig {
            max_restarts: Some(1),
            ..config("definitely-not-a-real-lsp-binary", &[".ts"])
        },
        root.path(),
    )
    .with_test_timing();
    instance.restart(None).unwrap_err();
    instance.restart(None).unwrap_err();
    let error = instance
        .restart(None)
        .expect_err("the third attempt is past maxRestarts=1");
    assert_eq!(
        error.to_string(),
        "Max restart attempts (1) exceeded for server 'capped'",
        "LSPServerInstance.ts:315-317 verbatim"
    );
}

#[test]
fn reading_the_config_file_propagates_a_missing_path() {
    let error = load_lsp_server_configs(Path::new("Z:\\no-such\\lsp.json")).unwrap_err();
    assert!(
        error.to_string().contains("could not read LSP config"),
        "{error}"
    );
    // A real file round-trips through the same entry point.
    let root = tempdir();
    let path = root.path().join(".lsp.json");
    write_file(
        &path,
        r#"{"ts":{"command":"typescript-language-server","args":["--stdio"],"extensionToLanguage":{".ts":"typescript"}}}"#,
    );
    let loaded = load_lsp_server_configs(&path).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].0, "ts");
    assert_eq!(loaded[0].1.args, Some(vec!["--stdio".to_string()]));
}

// ============================================================================
// The production runtime (what the dispatch arm constructs)
// ============================================================================

#[test]
fn the_runtime_resolves_relative_paths_against_the_workspace() {
    let root = tempdir();
    let home = tempdir();
    let runtime = LspToolRuntime::new(root.path(), home.path());
    let context = runtime.context();
    // A relative path joins the workspace root, exactly as `expandPath` does.
    assert_eq!((context.expand)("a.ts"), root.path().join("a.ts"));
    assert_eq!(context.cwd, root.path());
    assert_eq!(context.is_windows, cfg!(windows));
    // `~` resolves to the pinned home, never the operator's real one.
    assert_eq!((context.expand)("~"), home.path());
    assert_eq!((context.expand)("~/x.ts"), home.path().join("x.ts"));
}

#[test]
fn the_runtime_drives_the_tool_end_to_end_through_the_production_expand() {
    // This is the path the dispatch arm takes: no test-injected closure, the
    // production `expand`/`check_ignore` pair doing the work, and a *relative*
    // filePath so the resolution step is on the critical path.
    let server = FakeServer::new();
    let workspace = tempdir();
    let file = workspace.path().join("target.ts");
    write_file(&file, "const x = 1\n");
    let mut owned = synced_pool(&server, workspace.path());
    let runtime = LspToolRuntime::new(workspace.path(), workspace.path());
    let output = call(
        Some(&mut owned),
        &json!({"operation":"goToDefinition","filePath":"target.ts","line":1,"character":7}),
        &runtime.context(),
    )
    .unwrap();
    assert_eq!(
        output.result, "Defined in /fake/target.ts:10:3",
        "{output:?}"
    );
    assert_eq!(output.operation, "goToDefinition");
}

#[test]
fn check_ignore_yields_nothing_outside_a_repository() {
    let root = outside_workspace_tempdir();
    // `git check-ignore` exits 128 outside a repo, so the helper reports "nothing
    // ignored" rather than failing the tool call the way a bare `?` would.
    assert!(
        git_check_ignore(&[format!("{}", root.path().display())], root.path()).is_none(),
        "a non-repo directory must yield None, not an error"
    );
}

// ============================================================================
// Crash detection and restart (LSPClient.ts:156-166 → LSPServerInstance.ts:121)
// ============================================================================

/// A server that initializes normally and then dies with `exit_code` the first
/// time it is asked for a definition.
///
/// The shape is `FAKE_SERVER`'s, with one branch swapped: instead of answering,
/// the definition request flushes and exits, which is what a crashing language
/// server looks like from the client's side of the pipe.
fn crashing_server(exit_code: i32) -> String {
    format!(
        r#"
import json, sys

log_path = sys.argv[1]

def read_message(stream):
    headers = {{}}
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
        write_message({{'jsonrpc': '2.0', 'id': message['id'], 'result': {{'capabilities': {{}}}}}})
    elif method == 'textDocument/definition':
        # Crash mid-operation: no reply, no error, just a dying process.
        sys.stdout.buffer.flush()
        sys.exit({exit_code})
    elif method == 'shutdown':
        write_message({{'jsonrpc': '2.0', 'id': message['id'], 'result': None}})
    elif method == 'exit':
        break
    elif 'id' in message:
        write_message({{'jsonrpc': '2.0', 'id': message['id'], 'result': None}})
"#
    )
}

#[test]
fn a_crashed_server_is_noticed_and_restarts_on_the_next_call() {
    // Legacy: `process.on('exit')` fires `onCrash` (`LSPClient.ts:156-166`), the
    // instance turns `error` (`LSPServerInstance.ts:121-125`), and the next
    // `ensureServerStarted` restarts it. Two halves, measured separately: the
    // instance's reaction to the exit, then the pool's recovery through the
    // public call the tool makes.
    let root = tempdir();
    let script = root.path().join("crashing_lsp.py");
    write_file(&script, &crashing_server(3));
    let log_path = root.path().join("frames.log");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log_path.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };

    // Half 1: the in-flight request dies with the pipe, and the next observation
    // of the child turns the instance to `error` with the legacy texts.
    let mut instance =
        LspServerInstance::new("doomed", config.clone(), root.path()).with_test_timing();
    instance.start(None).expect("the first handshake succeeds");
    assert!(instance.is_healthy());
    assert_eq!(instance.crash_recovery_count(), 0);
    let during = instance
        .send_request("textDocument/definition", &json!({}))
        .expect_err("the server dies instead of answering");
    assert!(
        during.to_string().contains("connection closed"),
        "the in-flight request sees the pipe go: {during}"
    );
    assert!(
        instance.observe_crash(),
        "the non-zero exit is observed on the next poll"
    );
    assert_eq!(instance.state(), ServerState::Error);
    assert_eq!(
        instance.last_error(),
        Some("LSP server doomed crashed with exit code 3"),
        "LSPClient.ts:161-163 — the crash text names the exit code"
    );
    assert_eq!(
        instance.crash_recovery_count(),
        1,
        "LSPServerInstance.ts:124 increments on a crash"
    );
    assert!(
        !instance.is_healthy(),
        "an errored server blocks the health check"
    );
    // A second poll does not double-count: the exit has already been applied.
    assert!(!instance.observe_crash());
    assert_eq!(instance.crash_recovery_count(), 1);

    // Half 2: the pool restarts it on the next call, because
    // `ensureServerStarted` observes the crash first and then sees `error`.
    let (pool, failures) = LspServerPool::new(&[("doomed".to_string(), config)], root.path(), None);
    assert!(failures.is_empty());
    let pool = &mut pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "x\n");
    let path = file.to_string_lossy().into_owned();
    pool.send_request(&path, "textDocument/definition", &json!({}))
        .expect_err("the server dies instead of answering");
    // `open_file` is what the tool reaches first (it didOpens before requesting),
    // so recovery is measured through it.
    pool.open_file(&path, "x\n")
        .expect("the restarted server accepts didOpen");
    assert_eq!(
        pool.state_of("doomed"),
        Some(ServerState::Running),
        "LSPServerManager.ts:219-241 restarts an errored server"
    );
    assert_eq!(
        pool.crash_recovery_count_of("doomed"),
        Some(0),
        "a successful start clears the crash counter (`:252`)"
    );
}

#[test]
fn a_clean_exit_is_not_a_crash() {
    // Legacy's guard is `code !== 0 && code !== null` (`LSPClient.ts:157`), so an
    // exit 0 must leave the crash path untouched.
    let root = tempdir();
    let script = root.path().join("clean_exit.py");
    write_file(&script, &crashing_server(0));
    let log_path = root.path().join("frames.log");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log_path.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    let mut client = LspClient::start("clean", &config, root.path(), None)
        .expect("the handshake succeeds")
        .with_read_timeout(Duration::from_secs(30));
    let request = client
        .send_request("textDocument/definition", &json!({}))
        .expect_err("the process is gone, so no reply arrives");
    assert!(request.message.contains("connection closed"), "{request:?}");
    // The observation itself is not a crash: exit 0 leaves `observe_exit` silent
    // apart from clearing `initialized`, which is legacy's `isInitialized = false`.
    client
        .observe_exit()
        .expect("exit 0 is not the crash branch (LSPClient.ts:157)");
    assert!(!client.has_crashed(), "no crash text was recorded");
}

#[test]
fn a_start_failure_does_not_consume_the_crash_restart_budget() {
    // Legacy bumps `crashRecoveryCount` only in the crash callback
    // (`LSPServerInstance.ts:121-125`); `start()`'s catch (`:252-262`) does not.
    // A config that simply cannot spawn must therefore never trip the cap.
    let root = tempdir();
    let mut instance = LspServerInstance::new(
        "spawnless",
        LspServerConfig {
            max_restarts: Some(0),
            ..config("definitely-not-a-real-lsp-binary", &[".ts"])
        },
        root.path(),
    )
    .with_test_timing();
    for _ in 0..3 {
        instance.start(None).unwrap_err();
    }
    assert_eq!(
        instance.crash_recovery_count(),
        0,
        "start failures are not crashes"
    );
    assert_eq!(instance.state(), ServerState::Error);
}

#[test]
fn a_startup_timeout_is_reported_with_the_legacy_text() {
    // `withTimeout(initPromise, config.startupTimeout, …)` (`:241-248`). The fake
    // accepts the initialize frame and never answers, which is the case that
    // timeout exists for.
    let root = tempdir();
    let script = root.path().join("silent_lsp.py");
    write_file(
        &script,
        r#"
import sys, time
# Read the initialize frame, then never reply and never exit.
sys.stdin.buffer.readline()
time.sleep(60)
"#,
    );
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![script.to_string_lossy().into_owned()]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        startup_timeout: Some(1),
        ..LspServerConfig::default()
    };
    let mut instance = LspServerInstance::new("slow", config, root.path());
    let error = instance
        .start(None)
        .expect_err("a silent server must time out");
    assert_eq!(
        error.to_string(),
        "LSP server 'slow' timed out after 1ms during initialization",
        "LSPServerInstance.ts:241-246 verbatim"
    );
    assert_eq!(instance.state(), ServerState::Error);
    assert_eq!(
        instance.crash_recovery_count(),
        0,
        "a timeout is a start failure, not a crash"
    );
}

#[test]
fn no_startup_timeout_means_no_deadline_on_the_handshake() {
    // The same silent server with `startupTimeout` unset must wait forever, which
    // is what legacy's `else { await initPromise }` branch does (`:247-249`).
    // Proving "forever" needs a bound, so this asserts the *absence* of the
    // timeout text on a server that does answer late: 300 ms is longer than the
    // 1 ms deadline above, and would fail there.
    let root = tempdir();
    let script = root.path().join("late_lsp.py");
    write_file(
        &script,
        r#"
import json, sys, time

def read(stream):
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
    return json.loads(stream.read(int(headers['content-length'])).decode('utf-8'))

def write(payload):
    body = json.dumps(payload).encode('utf-8')
    sys.stdout.buffer.write(b'Content-Length: ' + str(len(body)).encode('ascii') + b'\r\n\r\n' + body)
    sys.stdout.buffer.flush()

stdin = sys.stdin.buffer
while True:
    message = read(stdin)
    if message is None:
        break
    if message.get('method') == 'initialize':
        time.sleep(0.3)
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': {'capabilities': {}}})
    elif message.get('method') == 'shutdown':
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif message.get('method') == 'exit':
        break
    elif 'id' in message:
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
"#,
    );
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![script.to_string_lossy().into_owned()]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    let mut instance = LspServerInstance::new("late", config, root.path());
    instance
        .start(None)
        .expect("a slow but answering server starts");
    assert!(instance.is_healthy());
    instance.stop().expect("clean shutdown");
}

// ============================================================================
// The two-legged call hierarchy, on the wire
// ============================================================================

/// A server that answers `prepareCallHierarchy` with one item and then asserts
/// the follow-up request carries that item under `item`, answering per leg.
fn call_hierarchy_server() -> &'static str {
    r#"
import json, sys

log_path = sys.argv[1]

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

ITEM = {'name': 'target', 'kind': 12, 'detail': 'src/mod.rs',
        'uri': 'file:///fake/lib.ts',
        'range': {'start': {'line': 4, 'character': 0}, 'end': {'line': 4, 'character': 9}},
        'selectionRange': {'start': {'line': 4, 'character': 3}, 'end': {'line': 4, 'character': 9}}}

def call_item(name, line):
    return {'name': name, 'kind': 12, 'uri': 'file:///fake/lib.ts',
            'range': {'start': {'line': line, 'character': 0}, 'end': {'line': line, 'character': 5}},
            'selectionRange': {'start': {'line': line, 'character': 0}, 'end': {'line': line, 'character': 5}}}

stdin = sys.stdin.buffer
while True:
    message = read_message(stdin)
    if message is None:
        break
    record(message)
    method = message.get('method')
    if method == 'initialize':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {'capabilities': {}}})
    elif method == 'textDocument/prepareCallHierarchy':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': [ITEM]})
    elif method == 'callHierarchy/incomingCalls':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': [
            {'from': call_item('caller', 11), 'fromRanges': [
                {'start': {'line': 11, 'character': 2}, 'end': {'line': 11, 'character': 8}}]}]})
    elif method == 'callHierarchy/outgoingCalls':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': [
            {'to': call_item('callee', 21), 'fromRanges': [
                {'start': {'line': 4, 'character': 6}, 'end': {'line': 4, 'character': 8}}]}]})
    elif method == 'shutdown':
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif method == 'exit':
        break
    elif 'id' in message:
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
"#
}

#[test]
fn incoming_and_outgoing_calls_send_the_item_back_and_parse_the_second_leg() {
    // Neither leg had a wire test before: the formatter tests cover the shapes,
    // and `method_and_params` covers the first request, but nothing asserted that
    // `items[0]` is what the second request's `item` field carries
    // (`LSPTool.ts:322-326`) or that the second reply reaches the formatter.
    let root = tempdir();
    let script = root.path().join("call_hierarchy.py");
    write_file(&script, call_hierarchy_server());
    let log_path = root.path().join("frames.log");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log_path.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    let (pool, failures) = LspServerPool::new(&[("hier".to_string(), config)], root.path(), None);
    assert!(failures.is_empty());
    let pool = &mut pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "function target() {}\n");
    let path = file.to_string_lossy().into_owned();
    let cwd = root.path().to_path_buf();
    let expand = |p: &str| PathBuf::from(p);
    let check_ignore = |_batch: &[String], _cwd: &Path| Some(Vec::new());
    let context = context_for(&cwd, &expand, &check_ignore);

    let incoming = call(
        Some(pool),
        &json!({"operation":"incomingCalls","filePath":path,"line":5,"character":4}),
        &context,
    )
    .unwrap();
    assert_eq!(
        incoming.result,
        "Found 1 incoming call:\n\n/fake/lib.ts:\n  caller (Function) - Line 12 [calls at: 12:3]",
        "{incoming:?}"
    );
    assert_eq!(incoming.result_count, Some(1));
    assert_eq!(incoming.file_count, Some(1));

    let outgoing = call(
        Some(pool),
        &json!({"operation":"outgoingCalls","filePath":path,"line":5,"character":4}),
        &context,
    )
    .unwrap();
    assert_eq!(
        outgoing.result,
        "Found 1 outgoing call:\n\n/fake/lib.ts:\n  callee (Function) - Line 22 [called from: 5:7]",
        "{outgoing:?}"
    );

    // Every request on the wire, with the two-legged pair pinned by payload.
    let frames: Vec<Value> = std::fs::read_to_string(&log_path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("recorded frame is JSON"))
        .collect();
    let requests: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame.get("id").is_some() && frame.get("method").is_some())
        .collect();
    let methods: Vec<&str> = requests
        .iter()
        .map(|frame| frame["method"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        methods,
        vec![
            "initialize",
            "textDocument/prepareCallHierarchy",
            "callHierarchy/incomingCalls",
            "textDocument/prepareCallHierarchy",
            "callHierarchy/outgoingCalls",
        ],
        "each operation re-prepares, then asks its own leg"
    );
    // `LSPTool.ts:274-277` builds the position 1-based → 0-based.
    assert_eq!(
        requests[1]["params"]["position"],
        json!({"line": 4, "character": 3})
    );
    // The second leg carries the FIRST item verbatim, under `item` — the whole
    // point of the two-step dance.
    let sent_item = &requests[2]["params"]["item"];
    assert_eq!(sent_item["name"], json!("target"));
    assert_eq!(sent_item["uri"], json!("file:///fake/lib.ts"));
    assert_eq!(sent_item["detail"], json!("src/mod.rs"));
    assert_eq!(
        sent_item["selectionRange"]["start"]["character"],
        json!(3),
        "the selectionRange survives the round trip"
    );
    assert_eq!(requests[4]["params"]["item"]["name"], json!("target"));
}

#[test]
fn a_missing_server_operation_error_reaches_the_tool_result() {
    // The error half of the same seam: the server answers the first leg with a
    // JSON-RPC error, and the tool must surface legacy's
    // "Error performing <op>: <message>" text (`LSPTool.ts:396-407`) rather than
    // return an error to the executor.
    let root = tempdir();
    let script = root.path().join("erroring_hierarchy.py");
    write_file(
        &script,
        r#"
import json, sys

def read(stream):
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
    return json.loads(stream.read(int(headers['content-length'])).decode('utf-8'))

def write(payload):
    body = json.dumps(payload).encode('utf-8')
    sys.stdout.buffer.write(b'Content-Length: ' + str(len(body)).encode('ascii') + b'\r\n\r\n' + body)
    sys.stdout.buffer.flush()

stdin = sys.stdin.buffer
while True:
    message = read(stdin)
    if message is None:
        break
    method = message.get('method')
    if method == 'initialize':
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': {'capabilities': {}}})
    elif method == 'textDocument/prepareCallHierarchy':
        write({'jsonrpc': '2.0', 'id': message['id'],
               'error': {'code': -32603, 'message': 'no call hierarchy here'}})
    elif method == 'shutdown':
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
    elif method == 'exit':
        break
    elif 'id' in message:
        write({'jsonrpc': '2.0', 'id': message['id'], 'result': None})
"#,
    );
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![script.to_string_lossy().into_owned()]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    let (pool, failures) = LspServerPool::new(&[("noisy".to_string(), config)], root.path(), None);
    assert!(failures.is_empty());
    let pool = &mut pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "x\n");
    let cwd = root.path().to_path_buf();
    let expand = |p: &str| PathBuf::from(p);
    let check_ignore = |_batch: &[String], _cwd: &Path| Some(Vec::new());
    let context = context_for(&cwd, &expand, &check_ignore);
    let output = call(
        Some(pool),
        &json!({"operation":"incomingCalls","filePath":file.to_string_lossy(),"line":1,"character":1}),
        &context,
    )
    .unwrap();
    assert_eq!(
        output.result,
        "Error performing incomingCalls: LSP request 'textDocument/prepareCallHierarchy' failed for server 'noisy': no call hierarchy here",
        "LSPServerInstance.ts:405-407 wrapped by LSPTool.ts:396-407"
    );
    assert_eq!(output.result_count, None);
    assert_eq!(output.file_count, None);
}

// ============================================================================
// Workspace-folder resolution — measured against Node's `path.resolve`
// ============================================================================

/// `pathToFileURL(config.workspaceFolder)` absolutizes first, so the pool's
/// workspace root stands in for `process.cwd()`. The Node probe
/// (`node -e "path.resolve(...); pathToFileURL(...)"`, this host) recorded:
/// `'.'` → no trailing slash, `'./'` → trailing slash, `'ws/'` → trailing slash,
/// `'ws/.'` → no trailing slash, `'/'` → the current drive root, `'\ws'` → the
/// current drive root plus `ws`, and the drive-relative `'C:ws'` → `'C:\ws'`.
/// The last one is the case Rust's `Path::join` gets wrong on its own: a disk
/// prefix makes `push` replace the whole path and leave the result relative.
#[test]
fn workspace_folder_resolution_matches_the_node_path_table() {
    let root = PathBuf::from(r"E:\repo\ws-root");
    let cases: [(Option<&str>, PathBuf); 14] = [
        (None, root.clone()),
        (Some(""), root.clone()),
        (Some("ws"), root.join("ws")),
        (Some("ws/"), root.join("ws/")),
        (Some("."), root.join(".")),
        (Some("./"), root.join("./")),
        (Some("ws/."), root.join("ws/.")),
        (Some("ws/../other"), root.join("ws/../other")),
        (Some("../up"), root.join("../up")),
        (Some(r"\rooted"), PathBuf::from(r"E:\rooted")),
        (Some("/"), PathBuf::from("E:/")),
        (Some("C:ws"), PathBuf::from(r"C:\ws")),
        (Some("C:"), PathBuf::from(r"C:\")),
        (Some("D:/other"), PathBuf::from(r"D:\other")),
    ];
    for (configured, expected) in cases {
        let config = LspServerConfig {
            workspace_folder: configured.map(str::to_owned),
            ..LspServerConfig::default()
        };
        assert_eq!(
            resolve_workspace_folder(&config, &root),
            expected,
            "workspaceFolder = {configured:?}"
        );
    }

    // The URI side of the same table: `pathToFileURL` normalizes `.`/`..` and
    // keeps a trailing slash only when the resolved input ends with one.
    let url = |relative: &str| {
        let config = LspServerConfig {
            workspace_folder: Some(relative.to_string()),
            ..LspServerConfig::default()
        };
        path_to_file_url(
            &resolve_workspace_folder(&config, &root).to_string_lossy(),
            true,
        )
    };
    assert_eq!(url("."), "file:///E:/repo/ws-root");
    assert_eq!(url("./"), "file:///E:/repo/ws-root/");
    assert_eq!(url("ws/"), "file:///E:/repo/ws-root/ws/");
    assert_eq!(url("ws/."), "file:///E:/repo/ws-root/ws");
    assert_eq!(url("ws/../other"), "file:///E:/repo/ws-root/other");
    assert_eq!(url("../up"), "file:///E:/repo/up");
    assert_eq!(url("/"), "file:///E:/");
    assert_eq!(url(r"\rooted"), "file:///E:/rooted");
    assert_eq!(url("C:ws"), "file:///C:/ws");
}

// ============================================================================
// Pool lifecycle: the teardown beyond the `/reload-plugins` rebuild
// ============================================================================

/// A stdio server that records every frame and answers `initialize`, but never
/// answers `shutdown` — the wedged peer the cleanup deadline exists for.
const WEDGED_SERVER: &str = r#"
import json, sys

log_path = sys.argv[1]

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
        write_message({'jsonrpc': '2.0', 'id': message['id'], 'result': {'capabilities': {}}})
    elif method == 'exit':
        break
    # `shutdown` is recorded and deliberately left unanswered.
"#;

fn wedged_server(root: &Path) -> (LspServerConfig, PathBuf) {
    let script = root.join("wedged_lsp.py");
    write_file(&script, WEDGED_SERVER);
    let log_path = root.join("wedged-frames.log");
    let config = LspServerConfig {
        command: "python".to_string(),
        args: Some(vec![
            script.to_string_lossy().into_owned(),
            log_path.to_string_lossy().into_owned(),
        ]),
        extension_to_language: HashMap::from([(".ts".to_string(), "typescript".to_string())]),
        ..LspServerConfig::default()
    };
    (config, log_path)
}

fn frame_methods(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|frame| {
            frame
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

#[test]
fn a_pool_shutdown_keeps_the_protocol_goodbye_when_a_deadline_is_given() {
    let server = FakeServer::new();
    let root = tempdir();
    let (pool, failures) =
        LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None);
    assert!(failures.is_empty(), "{failures:?}");
    let mut pool = pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "x\n");
    pool.open_file(&file.to_string_lossy(), "x\n")
        .expect("starting the server is what leaves it Running");
    assert_eq!(pool.state_of("fake"), Some(ServerState::Running));

    pool.shutdown_with_deadline(Some(Duration::from_secs(5)))
        .expect("the fake answers shutdown");
    assert_eq!(pool.server_count(), 0, "shutdown clears the table");
    assert!(!pool.is_lsp_connected());
    assert_eq!(
        frame_methods(&server.log_path),
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "shutdown",
            "exit"
        ],
        "a bounded shutdown still sends the protocol goodbye"
    );
}

#[test]
fn a_wedged_shutdown_is_bounded_by_the_deadline() {
    let root = tempdir();
    let (config, log_path) = wedged_server(root.path());
    let (pool, failures) = LspServerPool::new(&[("wedged".to_string(), config)], root.path(), None);
    assert!(failures.is_empty(), "{failures:?}");
    let mut pool = pool.with_test_timing();
    let file = root.path().join("target.ts");
    write_file(&file, "x\n");
    pool.open_file(&file.to_string_lossy(), "x\n").unwrap();
    assert_eq!(pool.state_of("wedged"), Some(ServerState::Running));

    let started = std::time::Instant::now();
    let error = pool
        .shutdown_with_deadline(Some(Duration::from_millis(250)))
        .expect_err("the server never answers shutdown");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the deadline must bound the handshake, took {:?}",
        started.elapsed()
    );
    assert!(
        format!("{error:#}").contains("did not reply in time"),
        "{error:#}"
    );
    assert_eq!(
        pool.server_count(),
        0,
        "the table is cleared even on failure"
    );
    assert!(!pool.is_lsp_connected());
    assert_eq!(
        frame_methods(&log_path),
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "shutdown"
        ],
        "the goodbye was attempted; `exit` cannot follow an unanswered shutdown"
    );
    assert!(
        pool.shutdown_with_deadline(Some(Duration::from_millis(50)))
            .is_ok(),
        "a second shutdown is a no-op"
    );
}

#[test]
fn local_tools_shutdown_lsp_pool_stops_the_shared_pool() {
    let server = FakeServer::new();
    let root = tempdir();
    let mut local = crate::tools::LocalTools::new(root.path()).expect("executor");
    let (pool, failures) =
        LspServerPool::new(&[("fake".to_string(), server.config())], root.path(), None);
    assert!(failures.is_empty(), "{failures:?}");
    local.set_lsp_pool(pool.with_test_timing());
    assert!(local.is_lsp_connected(), "a configured server connects");
    let file = root.path().join("target.ts");
    write_file(&file, "x\n");
    {
        let shared = local.lsp_pool_handle().expect("pool handle");
        let mut pool = shared.lock().unwrap();
        pool.open_file(&file.to_string_lossy(), "x\n").unwrap();
        assert_eq!(pool.state_of("fake"), Some(ServerState::Running));
    }

    local
        .shutdown_lsp_pool(DEFAULT_SHUTDOWN_DEADLINE)
        .expect("teardown path stops the server");
    assert!(!local.is_lsp_connected(), "the shared pool is emptied");
    assert_eq!(
        frame_methods(&server.log_path),
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "shutdown",
            "exit"
        ],
        "the teardown reaches the real client"
    );
}
