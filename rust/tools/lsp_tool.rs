//! The `LSP` tool: JSON-RPC framing, the language-server client and pool, input
//! validation and the dispatch path.
//!
//! Legacy spec: `src/tools/LSPTool/` (6 files, 1846 lines) plus
//! `src/services/lsp/` (8 files, 2232 lines). Covered here and in
//! [`formatters`]:
//!
//! * `LSPTool/prompt.ts` — tool name and description, byte for byte;
//! * `LSPTool/LSPTool.ts` — the input schema, `validateInput`'s ordered checks
//!   and error codes, the operation→method mapping, the 10 MB guard, the
//!   two-step call-hierarchy request, the gitignore filter over returned
//!   locations, and the `{operation, result, filePath, resultCount, fileCount}`
//!   output;
//! * `LSPTool/formatters.ts` — all nine result formatters (see [`formatters`]);
//! * `services/lsp/LSPClient.ts` — stdio framing, the request pump and the
//!   `shutdown`/`exit` stop sequence;
//! * `services/lsp/LSPServerInstance.ts` — the state machine, the exact
//!   `initialize` parameter block and the ContentModified retry ladder;
//! * `services/lsp/LSPServerManager.ts` — extension routing, the `openFile` /
//!   `isFileOpen` bookkeeping and the `didOpen` payload;
//! * `services/lsp/manager.ts` — `isLspConnected()`, which backs `isEnabled()`.
//!
//! # How the parked diagnostics module gets used
//!
//! A server pushes `textDocument/publishDiagnostics` at any moment.
//! [`LspClient::accept_diagnostics`] hands the push to that server's
//! [`crate::lsp_diagnostics::PassiveDiagnosticsHandler`], which makes the whole
//! `passiveFeedback.ts` decision: invalid params and empty batches are dropped
//! uncounted, an off-shape push is counted against the consecutive-failure
//! streak (three in a row warns), and a deliverable batch is mapped by
//! [`crate::lsp_diagnostics::format_diagnostics_for_attachment`] and parked with
//! [`crate::lsp_diagnostics::LspDiagnosticRegistry::register_pending`] for the
//! attachment system, which drains it with
//! [`crate::lsp_diagnostics::LspDiagnosticRegistry::check_for_diagnostics`].
//! The streak itself is session state ([`DiagnosticFailureSlot`], owned by
//! [`LspServerInstance`] and handed to the handler its client routes through),
//! not client state: legacy's `diagnosticFailures` map lives in
//! `registerLSPNotificationHandlers`, so a server restart resumes the count
//! instead of clearing it — and one push updates one counter.
//! Registration runs once per pool — [`LspServerPool::new`] and
//! [`LspServerPool::set_diagnostics_sink`], the `manager.ts:190` point — through
//! [`crate::lsp_diagnostics::register_notification_handlers`].
//! URI resolution is injected through [`resolve_diagnostic_uri`] — the caller side
//! of the seam `lsp_diagnostics.rs` documented for `fileURLToPath`.
//!
//! # Where plugin discovery lives
//!
//! `utils/plugins/lspPluginIntegration.ts` is ported in `plugins.rs`
//! ([`crate::plugins::resolve_all_plugin_lsp_servers`]): both sources, the
//! `${CLAUDE_PLUGIN_ROOT}` / `${user_config.X}` / env substitution, the
//! `plugin:{name}:{server}` scope and the registration filter. `main.rs`
//! resolves that list and hands it to [`LspServerPool::new`] behind the same
//! gate legacy uses (`ENABLE_LSP_TOOL` + [`LspServerPool::is_lsp_connected`]).
//! This module consumes the validated [`LspServerConfig`] values and owns
//! everything from `initialize` onward.
//!
//! # What is deliberately NOT here
//!
//! * **`LSPTool/UI.tsx` and `symbolContext.ts`.** Ink renderers plus the 64 KB
//!   symbol peek they call. The TUI is `ratatui` and is not a component-by-
//!   component Ink translation, so there is no consumer to match yet.
//! * **`$/setTrace`.** `LSPClient.ts:216` calls `connection.trace(Verbose, …)`.
//!   The frame probe (`.tmp-vim-probe/lsp-client-sequence-oracle.ts`, driving the
//!   real client under bun 1.4.0 against a fake stdio server) recorded the
//!   outbound sequence as `initialize`, `initialized`, `didOpen`, `<request>`,
//!   `shutdown`, `exit` — with **no** `$/setTrace` frame reaching the server,
//!   because vscode-jsonrpc only sends it once the server opts in. Emitting none
//!   matches what the legacy client actually sends.

// Explicit paths: the file sits next to `lsp_tool.rs` in the real tree, and an
// implicit `mod formatters;` does not resolve through the scratch crate's
// `#[path]` indirection.
#[path = "lsp_tool/formatters.rs"]
mod formatters;

pub use formatters::{
    format_document_symbol_result, format_find_references_result, format_go_to_definition_result,
    format_hover_result, format_incoming_calls_result, format_outgoing_calls_result,
    format_prepare_call_hierarchy_result, format_workspace_symbol_result,
};

use crate::lsp_diagnostics::{
    DiagnosticFailureTracker, HandlerRegistration, LspDiagnosticRegistry, NotificationCapability,
    NotificationOutcome, PassiveDiagnosticsHandler, register_notification_handlers,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use super::ToolDefinition;
use super::json_ordered::Json;
use super::ordered_json::{Object, array, from_value};

#[cfg(test)]
#[path = "lsp_tool/discovery_tests.rs"]
mod discovery_tests;
#[cfg(test)]
#[path = "lsp_tool/tests.rs"]
mod tests;

// ============================================================================
// Tool identity — src/tools/LSPTool/prompt.ts
// ============================================================================

/// `LSP_TOOL_NAME` (`prompt.ts:1`).
pub const LSP_TOOL_NAME: &str = "LSP";

/// `DESCRIPTION`, which is both `description()` and `prompt()` (`prompt.ts:3-21`).
pub const DESCRIPTION: &str = "Interact with Language Server Protocol (LSP) servers to get code intelligence features.\n\nSupported operations:\n- goToDefinition: Find where a symbol is defined\n- findReferences: Find all references to a symbol\n- hover: Get hover information (documentation, type info) for a symbol\n- documentSymbol: Get all symbols (functions, classes, variables) in a document\n- workspaceSymbol: Search for symbols across the entire workspace\n- goToImplementation: Find implementations of an interface or abstract method\n- prepareCallHierarchy: Get call hierarchy item at a position (functions/methods)\n- incomingCalls: Find all functions/methods that call the function at a position\n- outgoingCalls: Find all functions/methods called by the function at a position\n\nAll operations require:\n- filePath: The file to operate on\n- line: The line number (1-based, as shown in editors)\n- character: The character offset (1-based, as shown in editors)\n\nNote: LSP servers must be configured for the file type. If no server is available, an error will be returned.";

/// The nine operations, in the order `schemas.ts`'s discriminated union declares
/// them. `LSPTool.ts:62-72`'s `z.enum` lists the same nine in the same order.
pub const LSP_OPERATIONS: [&str; 9] = [
    "goToDefinition",
    "findReferences",
    "hover",
    "documentSymbol",
    "workspaceSymbol",
    "goToImplementation",
    "prepareCallHierarchy",
    "incomingCalls",
    "outgoingCalls",
];

/// `isValidLSPOperation` (`schemas.ts:201-215`).
pub fn is_valid_lsp_operation(operation: &str) -> bool {
    LSP_OPERATIONS.contains(&operation)
}

/// `MAX_LSP_FILE_SIZE_BYTES` (`LSPTool.ts:53`).
pub const MAX_LSP_FILE_SIZE_BYTES: u64 = 10_000_000;

#[derive(Debug)]
enum LspDocumentRead {
    Content(String),
    TooLarge(u64),
}

/// Reads from the already-open document handle, allowing a growth race after
/// metadata inspection to consume at most one byte beyond the LSP limit.
fn read_lsp_document<R: Read>(reader: R, metadata_len: u64, path: &str) -> Result<LspDocumentRead> {
    if metadata_len > MAX_LSP_FILE_SIZE_BYTES {
        return Ok(LspDocumentRead::TooLarge(metadata_len));
    }

    let mut bytes = Vec::with_capacity(metadata_len as usize);
    let read_len = reader
        .take(MAX_LSP_FILE_SIZE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("'{path}' is not valid UTF-8"))?;
    if read_len as u64 > MAX_LSP_FILE_SIZE_BYTES {
        return Ok(LspDocumentRead::TooLarge(read_len as u64));
    }

    let content =
        String::from_utf8(bytes).with_context(|| format!("'{path}' is not valid UTF-8"))?;
    Ok(LspDocumentRead::Content(content))
}

/// `maxResultSizeChars: 100_000` (`LSPTool.ts:130`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_RESULT_SIZE_CHARS: usize = 100_000;

/// `searchHint` (`LSPTool.ts:129`). `ToolSearch` copies it onto the searchable
/// projection and scores a match at +4 (`ToolSearchTool.ts:282-285`), and it
/// counts as a match for `+required` terms (`:244-251`).
pub const SEARCH_HINT: &str = "code intelligence (definitions, references, symbols, hover)";

/// `isReadOnly()` (`LSPTool.ts:149-151`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const IS_READ_ONLY: bool = true;

/// `isConcurrencySafe()` (`LSPTool.ts:146-148`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const IS_CONCURRENCY_SAFE: bool = true;

/// `shouldDefer: true` (`LSPTool.ts:135`): legacy's `isDeferredTool` keeps the
/// schema behind a `ToolSearch` fetch instead of advertising it inline, which is
/// [`ToolDefinition::defer_loading`].
pub const SHOULD_DEFER: bool = true;

/// `userFacingName` comes from `UI.tsx`, which is not ported (no Ink here), so
/// the advertised name is the tool name.
pub fn definition() -> ToolDefinition {
    let mut definition = ToolDefinition::new(LSP_TOOL_NAME, DESCRIPTION, input_schema())
        .with_search_hint(SEARCH_HINT);
    definition.defer_loading = SHOULD_DEFER;
    definition
}

/// `inputSchema` (`LSPTool.ts:59-86`) — a `z.strictObject`, hence
/// `additionalProperties: false`. This is the *flat* schema on purpose: legacy
/// validates the `schemas.ts` discriminated union separately inside
/// `validateInput` "for better error messages", which is [`validate_input`].
pub fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "operation": {
                "type": "string",
                "enum": LSP_OPERATIONS,
                "description": "The LSP operation to perform"
            },
            "filePath": {
                "type": "string",
                "description": "The absolute or relative path to the file"
            },
            "line": {
                "type": "integer",
                "exclusiveMinimum": 0,
                "maximum": 9007199254740991i64,
                "description": "The line number (1-based, as shown in editors)"
            },
            "character": {
                "type": "integer",
                "exclusiveMinimum": 0,
                "maximum": 9007199254740991i64,
                "description": "The character offset (1-based, as shown in editors)"
            }
        },
        "required": ["operation", "filePath", "line", "character"],
        "additionalProperties": false
    })
}

/// The `ENABLE_LSP_TOOL` gate from `src/tools.ts`
/// (`...(isEnvTruthy(process.env.ENABLE_LSP_TOOL) ? [LSPTool] : [])`).
///
/// **Real name and default, confirmed in the source: `ENABLE_LSP_TOOL`, read
/// through `isEnvTruthy`, so unset is falsy — the tool is OFF by default** and
/// joins the base pool only for `1|true|yes|on`, trimmed and case-insensitive
/// (`src/utils/envUtils.ts`).
///
/// It is not the only gate. `LSPTool.isEnabled()` returns `isLspConnected()`
/// (`LSPTool.ts:137-139`): the manager singleton must exist and at least one
/// server must not be in the `error` state
/// ([`LspServerPool::is_lsp_connected`]). And `manager.ts:148` returns before
/// creating that singleton under `--bare` / `CLAUDE_CODE_SIMPLE`, so a bare
/// session is never connected regardless of the env. Gating on the env alone
/// would advertise a tool that can only answer "no server available".
pub fn enabled_from_env() -> bool {
    crate::config::env_truthy("ENABLE_LSP_TOOL")
}

/// The env half of `isBareMode()` (`envUtils.ts`). The `--bare` argv half belongs
/// to `cli_args.rs`, which this lane does not own.
pub fn bare_mode_from_env() -> bool {
    crate::config::env_truthy("CLAUDE_CODE_SIMPLE")
}

// ============================================================================
// File URIs — Node's url.pathToFileURL / url.fileURLToPath
// ============================================================================

/// The characters Node leaves unencoded in a `file:` path segment, measured
/// rather than guessed (`.tmp-vim-probe/lsp-encode-set.ts`, identical under bun
/// 1.4.0 and node): all printable ASCII **except** `"`, `#`, `%`, `<`, `>`, `?`,
/// `[`, `\`, `]`, `^`, `` ` ``, `{`, `|`, `}`, `~`. Note `%` itself is encoded
/// (`b%c.ts` → `b%25c.ts`), which is what makes the conversion round-trippable.
/// Space and the control range become `%XX`; non-ASCII becomes its UTF-8 bytes as
/// `%XX` (`é` → `%C3%A9`, `€` → `%E2%82%AC`).
fn segment_needs_encoding(scalar: char) -> bool {
    match scalar {
        ' ' | '"' | '#' | '%' | '<' | '>' | '?' | '[' | '\\' | ']' | '^' | '`' | '{' | '|'
        | '}' | '~' => true,
        other => !other.is_ascii_graphic(),
    }
}

fn encode_path_segment(segment: &str) -> String {
    let mut out = String::new();
    for scalar in segment.chars() {
        if !segment_needs_encoding(scalar) {
            out.push(scalar);
            continue;
        }
        if scalar.is_ascii() {
            out.push_str(&format!("%{:02X}", scalar as u32));
        } else {
            for byte in scalar.to_string().as_bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

/// `pathToFileURL(absolutePath).href`.
///
/// Measured behaviours reproduced here: separators become `/`, `.`/`..` segments
/// collapse (`C:\a\..\b.ts` → `file:///C:/b.ts`), a drive root keeps its trailing
/// slash (`C:\` → `file:///C:/`), the drive letter's case is preserved
/// (`c:\a\b.ts` → `file:///c:/a/b.ts`), and a UNC target keeps its authority
/// (`\\server\share\x.ts` → `file://server/share/x.ts`).
pub fn path_to_file_url(path: &str, is_windows: bool) -> String {
    // Workspace::root() is canonical on Windows. Its verbatim prefix is
    // neither a URI authority nor part of the document's identity.
    let path = if is_windows {
        crate::windows_unverbatim(path)
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    let separators: &[char] = if is_windows { &['\\', '/'] } else { &['/'] };
    let mut segments: Vec<&str> = Vec::new();
    for part in path.split(separators) {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let starts_with_double = is_windows && (path.starts_with("\\\\") || path.starts_with("//"));
    // For a UNC target the first non-empty segment *is* the authority; it is not
    // a path segment, so it comes off the front rather than being searched for
    // (which would also strip a later directory of the same name).
    let unc_authority = if starts_with_double && !segments.is_empty() {
        Some(segments.remove(0))
    } else {
        None
    };
    let drive_root = is_windows
        && segments.len() == 1
        && looks_like_drive_segment(segments[0])
        && (path.ends_with('\\') || path.ends_with('/'));
    // A trailing separator is kept as a trailing slash in the href (measured:
    // `C:\a\b\` → `file:///C:/a/b/`), because the URL parser treats the empty
    // final segment as a directory marker rather than dropping it.
    let trailing =
        !drive_root && !segments.is_empty() && (path.ends_with('\\') || path.ends_with('/'));
    let body: Vec<String> = segments
        .iter()
        .map(|segment| encode_path_segment(segment))
        .collect();
    let tail = body.join("/");
    let tail = if trailing { format!("{tail}/") } else { tail };
    if let Some(authority) = unc_authority {
        return format!("file://{}/{}", encode_path_segment(authority), tail);
    }
    if drive_root {
        return format!("file:///{}/", body.first().cloned().unwrap_or_default());
    }
    format!("file:///{tail}")
}

fn looks_like_drive_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Outcome of `fileURLToPath`: a path, or the message of the error Node throws
/// (which `passiveFeedback.ts:52-61` catches and answers by keeping the URI).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UriConversion {
    Path(String),
    Throws(String),
}

/// `fileURLToPath(href)`.
///
/// Measured on this host (`.tmp-vim-probe/lsp-uri-oracle.ts`), which is why the
/// throw cases are data rather than a guess:
/// * `file:///C:/a/b.ts` → `C:\a\b.ts`; `%20` decodes; a malformed `%zz` is kept
///   verbatim; `?query` and `#fragment` are dropped;
/// * `file:///C|/a/b.ts` → `C:\a\b.ts` (the alternate drive form Node accepts);
/// * `file:///tmp/a.ts` → **throws** "File URL path must be an absolute path": a
///   POSIX-shaped URI is invalid on a Windows host;
/// * a non-`file:` scheme → throws "The URL must be of scheme file".
pub fn file_url_to_path(uri: &str, is_windows: bool) -> UriConversion {
    const INVALID_PATH: &str = "File URL path must be an absolute path";
    const BAD_SCHEME: &str = "The URL must be of scheme file";
    let after_scheme = match uri.strip_prefix("file:") {
        Some(rest) => rest,
        None => return UriConversion::Throws(BAD_SCHEME.to_string()),
    };
    let (authority, path) = match after_scheme.strip_prefix("//") {
        // `file://authority/path` — or `file:///path`, where the authority is
        // empty and everything after the third slash is the path.
        Some(rest) => match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, String::new()),
        },
        None => ("", after_scheme.to_string()),
    };
    // Query and fragment are not part of the path.
    let path = path.split(['?', '#']).next().unwrap_or(&path).to_string();
    if is_windows {
        if authority.is_empty() {
            let body = path.strip_prefix('/').unwrap_or(&path);
            let bytes: Vec<char> = body.chars().collect();
            let drive_form = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && matches!(bytes[1], ':' | '|')
                && bytes[2] == '/';
            if drive_form {
                let drive = bytes[0];
                let tail: String = bytes[3..].iter().collect();
                return UriConversion::Path(format!(
                    "{drive}:\\{}",
                    decode_uri_path(&tail).replace('/', "\\")
                ));
            }
            return UriConversion::Throws(INVALID_PATH.to_string());
        }
        let decoded = decode_uri_path(&path);
        return UriConversion::Path(format!("\\\\{authority}{}", decoded.replace('/', "\\")));
    }
    if !path.starts_with('/') {
        return UriConversion::Throws(INVALID_PATH.to_string());
    }
    UriConversion::Path(decode_uri_path(&path))
}

/// The resolver `format_diagnostics_for_attachment` asks for: `file://` URIs go
/// through [`file_url_to_path`], and a throw keeps the original string — the
/// exact shape of `passiveFeedback.ts:47-61`, fallback included.
pub fn resolve_diagnostic_uri(uri: &str) -> String {
    if !uri.starts_with("file://") {
        return uri.to_string();
    }
    match file_url_to_path(uri, cfg!(windows)) {
        UriConversion::Path(path) => path,
        UriConversion::Throws(_) => uri.to_string(),
    }
}

/// `uriToFilePath` (`LSPTool.ts:538-550`) — the *lax* conversion the gitignore
/// filter uses, deliberately not `fileURLToPath`: strip the `file://` prefix,
/// drop the leading slash of a `/C:` Windows path, then `decodeURIComponent`
/// keeping the raw text if that throws.
pub fn uri_to_file_path_loose(uri: &str) -> String {
    let mut path = match uri.strip_prefix("file://") {
        Some(rest) => rest.to_string(),
        None => uri.to_string(),
    };
    if path.starts_with('/')
        && path
            .get(1..2)
            .is_some_and(|drive| drive.starts_with(char::is_alphabetic))
        && path.get(2..3) == Some(":")
    {
        path.remove(0);
    }
    match String::from_utf8(percent_decode_bytes(&path)) {
        Ok(decoded) => decoded,
        // `catch { use the un-decoded path }`
        Err(_) => path,
    }
}

/// `decodeURIComponent` for the `fileURLToPath` path, which is total in Node for
/// a URL it just parsed. Invalid UTF-8 after decoding is kept lossily.
fn decode_uri_path(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            match u8::from_str_radix(&input[index + 1..index + 3], 16) {
                Ok(value) => {
                    out.push(value);
                    index += 3;
                    continue;
                }
                Err(_) => {}
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

// ============================================================================
// JSON-RPC base framing — services/lsp/LSPClient.ts (vscode-jsonrpc)
// ============================================================================

/// `Content-Length: ` and CRLF, from `messageWriter.js:12-13`.
const CONTENT_LENGTH_PREFIX: &str = "Content-Length: ";
const CRLF: &str = "\r\n";

/// Encode one frame as `StreamMessageWriter` does: an ASCII `Content-Length`
/// header counting **bytes** of the UTF-8 body, a blank line, then the body, and
/// no `Content-Type`. Measured (`.tmp-vim-probe/lsp-framing-oracle.ts`, against
/// the real writer): a 114-byte initialize request is framed as the 24-byte
/// prefix `Content-Length: 114\r\n\r\n{`, 137 bytes total, `has_content_type:
/// false`; the same bytes round-trip through the real reader in one message.
pub fn encode_frame(body: &str) -> Vec<u8> {
    format!(
        "{CONTENT_LENGTH_PREFIX}{}{CRLF}{CRLF}{body}",
        body.as_bytes().len()
    )
    .into_bytes()
}

/// One inbound frame.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // Ordered framing API retained for the source-bound frame probe.
pub enum Frame {
    Message(Json),
    /// The peer closed its stdout.
    Eof,
}

/// Byte-level reader for the base protocol, independent of any process so the
/// framing is testable on a plain `Vec<u8>`.
#[derive(Default)]
pub struct FrameReader {
    buffer: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Take the next complete frame, or `Ok(None)` for a partial one. The two
    /// error texts are `messageReader.js:140` and `:145` verbatim, so a
    /// mis-framing server produces the legacy diagnostic.
    #[allow(dead_code)] // Keep the ordered decoder available to framing callers.
    pub fn next_frame(&mut self) -> Result<Option<Frame>> {
        self.next_message(|body| Json::parse(body).map(Frame::Message))
    }

    fn next_message<T>(&mut self, parse: impl FnOnce(&str) -> Result<T>) -> Result<Option<T>> {
        let Some(header_end) = find_subsequence(&self.buffer, b"\r\n\r\n") else {
            return Ok(None);
        };
        let header = String::from_utf8_lossy(&self.buffer[..header_end]).into_owned();
        let mut content_length: Option<usize> = None;
        for line in header.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("content-length") {
                continue;
            }
            let value = value.trim();
            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| anyhow!("Content-Length value must be a number. Got {value}"))?,
            );
        }
        let Some(length) = content_length else {
            return Err(anyhow!(
                "Header must provide a Content-Length property.\n{{}}"
            ));
        };
        let body_start = header_end + CRLF.len() * 2;
        let body_end = body_start
            .checked_add(length)
            .ok_or_else(|| anyhow!("Content-Length value exceeds addressable frame size."))?;
        if self.buffer.len() < body_end {
            return Ok(None);
        }
        let parsed = parse(&String::from_utf8_lossy(&self.buffer[body_start..body_end]));
        self.buffer.drain(..body_end);
        parsed.context("LSP message is not valid JSON").map(Some)
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn to_value(json: &Json) -> Value {
    serde_json::from_str(&json.to_string_indent(0)).unwrap_or(Value::Null)
}

// Decode on the stdout reader so the waiting caller can still observe cancellation.
// Fall back to the ordered parser for nonstandard input it used to accept.
fn parse_rpc_message(body: &str) -> Result<Value> {
    serde_json::from_str(body).or_else(|_| Json::parse(body).map(|json| to_value(&json)))
}

// ============================================================================
// Server configuration — services/lsp/types.ts + plugins/schemas.ts
// ============================================================================

/// `LspServerConfig` (`src/utils/plugins/schemas.ts`), the `.lsp.json` /
/// `manifest.lspServers` entry shape. `extensionToLanguage` doubles as the
/// routing table: the manager derives its extension map from its keys.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspServerConfig {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub extension_to_language: HashMap<String, String>,
    /// `'stdio' | 'socket'`, defaulting to `stdio`. Legacy's `LSPClient` is
    /// stdio-only, so a `socket` config is accepted and spoken to over stdio,
    /// which is what legacy does with it too.
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub initialization_options: Option<Value>,
    #[serde(default)]
    pub settings: Option<Value>,
    #[serde(default)]
    pub workspace_folder: Option<String>,
    #[serde(default)]
    pub startup_timeout: Option<u64>,
    #[serde(default)]
    pub shutdown_timeout: Option<u64>,
    #[serde(default)]
    pub restart_on_crash: Option<bool>,
    #[serde(default)]
    pub max_restarts: Option<u32>,
}

fn default_transport() -> String {
    "stdio".to_string()
}

/// The zod half of `LspServerConfigSchema` — the shape rules every parsed entry
/// must clear. Shared by [`parse_lsp_server_configs`] (where a bad shape rejects
/// the whole `.lsp.json` document, mirroring one `z.record(...).safeParse`) and
/// [`validate_server_config`] (the manager's registration check).
fn validate_config_shape(name: &str, config: &LspServerConfig) -> Result<()> {
    if config.command.contains(' ') && !config.command.starts_with('/') {
        bail!("Command should not contain spaces. Use args array for arguments.");
    }
    if config.command.trim().is_empty() {
        bail!("Server {name} missing required 'command' field");
    }
    if config.extension_to_language.is_empty() {
        bail!("Server {name} missing required 'extensionToLanguage' field");
    }
    Ok(())
}

/// The guards a config must clear, in the order legacy applies them: the zod
/// `refine`s, then `LSPServerManager.initialize`'s required-field checks, then
/// `createLSPServerInstance`'s two "not yet implemented" throws.
pub fn validate_server_config(name: &str, config: &LspServerConfig) -> Result<()> {
    validate_config_shape(name, config)?;
    if config.restart_on_crash.is_some() {
        bail!(
            "LSP server '{name}': restartOnCrash is not yet implemented. Remove this field from the configuration."
        );
    }
    if config.shutdown_timeout.is_some() {
        bail!(
            "LSP server '{name}': shutdownTimeout is not yet implemented. Remove this field from the configuration."
        );
    }
    Ok(())
}

/// Parse a `.lsp.json` document (`Record<string, LspServerConfig>`), preserving
/// key order so an extension claimed by two servers routes to the first one —
/// `Object.entries` order is what decides in the manager.
///
/// Only the zod-shape rules reject the whole document. A config that sets
/// `restartOnCrash` / `shutdownTimeout` is schema-valid (`schemas.ts:777-786`)
/// and fails later, in `createLSPServerInstance` (`LSPServerInstance.ts:95-103`),
/// which `LSPServerManager.initialize` runs inside a per-server `try/catch`
/// (`:136-144`) — so its valid siblings survive, and [`LspServerPool::new`]
/// reproduces that split.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_lsp_server_configs(raw: &str) -> Result<Vec<(String, LspServerConfig)>> {
    let json = Json::parse(raw).context("LSP config is not valid JSON")?;
    let entries = match json.as_object() {
        Some(entries) => entries,
        None => bail!("LSP config must be an object keyed by server name"),
    };
    entries
        .iter()
        .map(|(name, value)| {
            let config: LspServerConfig = serde_json::from_value(to_value(value))
                .with_context(|| format!("Invalid LSP server config for {name}"))?;
            validate_config_shape(name, &config)?;
            Ok((name.clone(), config))
        })
        .collect()
}

/// Read and parse a `.lsp.json` file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_lsp_server_configs(path: &Path) -> Result<Vec<(String, LspServerConfig)>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("could not read LSP config {}", path.display()))?;
    parse_lsp_server_configs(&raw)
}

// ============================================================================
// The client — services/lsp/LSPClient.ts
// ============================================================================

/// The `LspServerState` values `LSPServerInstance.ts` moves between
/// (`stopped → starting → running`, `running → stopping → stopped`,
/// `any → error`, `error → starting`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl ServerState {
    /// What `${state}` renders to in the legacy error texts.
    pub fn as_str(self) -> &'static str {
        match self {
            ServerState::Stopped => "stopped",
            ServerState::Starting => "starting",
            ServerState::Running => "running",
            ServerState::Stopping => "stopping",
            ServerState::Error => "error",
        }
    }
}

/// `LSP_ERROR_CONTENT_MODIFIED` (`LSPServerInstance.ts:17`).
pub const LSP_ERROR_CONTENT_MODIFIED: i64 = -32801;
/// `MAX_RETRIES_FOR_TRANSIENT_ERRORS` (`:22`).
pub const MAX_RETRIES_FOR_TRANSIENT_ERRORS: u32 = 3;
/// `RETRY_BASE_DELAY_MS` (`:28`) — the ladder is 500, 1000, 2000 ms.
pub const RETRY_BASE_DELAY_MS: u64 = 500;
/// `config.maxRestarts ?? 3` (`:142`, `:313`).
pub const DEFAULT_MAX_RESTARTS: u32 = 3;
/// How long the two fire-and-forget teardown paths wait for a server's `shutdown`
/// reply before killing it. Legacy never bounds the request, but
/// `reinitializeLspServerManager()` does not await the old manager
/// (`manager.ts:250-256`) and process exit must not hang on a wedged server.
pub const DEFAULT_SHUTDOWN_DEADLINE: Duration = Duration::from_secs(2);

const LSP_POLL_INTERVAL: Duration = Duration::from_millis(20);
// A single tool call, including queueing, startup and ContentModified retries.
const LSP_CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Each exchange shares one clock across writes, reads and reverse requests.
#[derive(Clone, Copy)]
struct RpcWait<'a> {
    deadline: Option<Instant>,
    cancelled: &'a dyn Fn() -> bool,
}

impl<'a> RpcWait<'a> {
    fn new(timeout: Option<Duration>, cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            deadline: timeout.and_then(|duration| Instant::now().checked_add(duration)),
            cancelled,
        }
    }

    fn remaining(self) -> Duration {
        self.deadline.map_or(Duration::MAX, |end| {
            end.saturating_duration_since(Instant::now())
        })
    }

    fn limited(self, timeout: Option<Duration>) -> Self {
        match timeout {
            Some(timeout) if timeout < self.remaining() => Self::new(Some(timeout), self.cancelled),
            _ => self,
        }
    }

    fn lock<'b, T>(self, lock: &'b Mutex<T>, name: &str) -> Result<std::sync::MutexGuard<'b, T>> {
        loop {
            let interval = self.check(name)?;
            match lock.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => thread::sleep(interval),
            }
        }
    }

    fn check(self, name: &str) -> Result<Duration> {
        if (self.cancelled)() {
            bail!("tool execution cancelled");
        }
        let remaining = self.remaining();
        if remaining.is_zero() {
            bail!("LSP server {name} did not reply in time");
        }
        Ok(remaining.min(LSP_POLL_INTERVAL))
    }

    fn recv<T>(self, receiver: &mpsc::Receiver<T>, child: &mut Child, name: &str) -> Result<T> {
        loop {
            match receiver.recv_timeout(self.check(name)?) {
                Ok(value) => return Ok(value),
                // A helper may keep the pipes open after the server has exited.
                Err(mpsc::RecvTimeoutError::Timeout) if child.try_wait()?.is_none() => {}
                Err(_) => bail!("LSP server {name} connection closed"),
            }
        }
    }
}

/// Where pushed diagnostics land: the `registerPendingLSPDiagnostic` registry.
pub type DiagnosticSink = Arc<Mutex<LspDiagnosticRegistry>>;

/// One server's `diagnosticFailures` entry (`passiveFeedback.ts:136-138`), shared
/// by every client that server's instance starts.
///
/// The alias and its constructor live in [`crate::lsp_diagnostics`], next to
/// [`DiagnosticFailureTracker`], because the handler that reads and writes it is
/// there; they are re-exported here so the instance/pool API keeps its existing
/// path. Legacy creates the map inside `registerLSPNotificationHandlers`, once
/// per manager, and the handler closures read and write it — so restarting a
/// server (`LSPServerInstance.restart()`) resumes the streak instead of clearing
/// it. [`LspServerInstance`] owns the slot and hands it to each [`LspClient`] it
/// creates, so the count and its last error outlive the client that recorded
/// them.
pub use crate::lsp_diagnostics::{DiagnosticFailureSlot, new_diagnostic_failure_slot};

/// A JSON-RPC failure, kept structured so the retry ladder can read the code the
/// way `LSPServerInstance.sendRequest` duck-types it off `error.code`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspRpcError {
    pub code: Option<i64>,
    pub message: String,
}

impl std::fmt::Display for LspRpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<anyhow::Error> for LspRpcError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            code: None,
            message: error.to_string(),
        }
    }
}

struct PendingWrite {
    bytes: Vec<u8>,
    done: mpsc::Sender<std::io::Result<()>>,
}

/// A live language server over stdio.
///
/// A reader thread owns the child's stdout and forwards complete frames. The
/// request path reads replies off that channel and, on the way, handles what the
/// server pushes: `textDocument/publishDiagnostics` → the registry, and the
/// reverse `workspace/configuration` request → one `null` per item
/// (`LSPServerManager.ts:125-135`).
pub struct LspClient {
    name: String,
    child: Option<Child>,
    #[cfg(windows)]
    process_job: Option<crate::lifecycle::windows_process::JobHandle>,
    stdin: Option<mpsc::Sender<PendingWrite>>,
    frames: mpsc::Receiver<Result<Option<Value>>>,
    next_id: i64,
    initialized: bool,
    /// Only this connection has received these `didOpen` notifications.
    opened_files: HashSet<String>,
    capabilities: Option<Value>,
    read_timeout: Option<Duration>,
    diagnostics: Option<DiagnosticSink>,
    /// This server's `textDocument/publishDiagnostics` handler
    /// (`passiveFeedback.ts:161-278`): param decoding, the registry registration
    /// and the failure streak. One per started client, exactly as
    /// `registerLSPNotificationHandlers` installs one per server — but it records
    /// into the instance's shared slot
    /// ([`DiagnosticFailureSlot`]) rather than a copy of its own, so the streak
    /// that survives a restart is the same entry the instance reads.
    diagnostics_handler: PassiveDiagnosticsHandler,
    /// `process.on('exit')`'s verdict (`LSPClient.ts:156-166`): the text
    /// `onCrash` handed `LSPServerInstance.ts:121-125`, once a non-zero exit has
    /// been observed. `None` means the process is still believed to be alive.
    crash: Option<String>,
    /// The peer closed its stdout. That is proof the process either exited or is
    /// about to, so [`LspClient::observe_exit`] may wait briefly for `try_wait`
    /// to catch it instead of reading a still-`running` status and reporting no
    /// crash.
    saw_eof: bool,
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl LspClient {
    fn terminate(&mut self) {
        self.initialized = false;
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A language server can delegate work to helper processes which keep
        // inherited stdio handles open. The Windows job is kill-on-close, so
        // dropping it after the root child reaps those descendants as well.
        #[cfg(windows)]
        self.process_job.take();
    }
}

#[cfg(test)]
fn is_lsp_secret_env_name(name: &str) -> bool {
    crate::security::is_subprocess_credential_env_name(name)
}

#[cfg(test)]
fn lsp_secret_env_names(
    names: impl IntoIterator<Item = std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    names
        .into_iter()
        .filter(|name| is_lsp_secret_env_name(&name.to_string_lossy()))
        .collect()
}

/// Apply the LSP child-process environment policy.
///
/// LSP servers are plugin-controlled processes, so this scrub is always on;
/// `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB` no longer controls their credential
/// boundary. Ordinary inherited variables remain available, as do the
/// `CLAUDE_PLUGIN_ROOT` / `CLAUDE_PLUGIN_DATA` metadata entries injected by
/// discovery. `config.env` is applied after this inherited scrub so explicit
/// non-secret settings and deliberate plugin metadata keep their existing
/// precedence. An explicit plugin env entry may intentionally re-add a secret;
/// that is an explicit per-server grant rather than inherited ambient access.
fn scrub_lsp_environment(command: &mut Command) {
    // `subprocessEnv()` spreads the upstream-proxy map into every child. Keep
    // that existing launch behavior before removing inherited credential names.
    for (key, value) in crate::upstream_proxy::get_upstream_proxy_env() {
        command.env(key, value);
    }
    crate::lifecycle::windows_process::subprocess_env::apply_lsp_environment(command, true, &[]);
}

/// `config.workspaceFolder || getCwd()` (`LSPServerInstance.ts:164`), with the
/// Node resolution rules a bare `Path::join` does not reproduce on Windows.
///
/// * `""` is JavaScript-falsy, so it means "not configured" rather than a cwd of
///   nowhere — [`LspClient::start`] used to spawn into the raw empty string.
/// * A relative value is resolved against the workspace root, the exact base
///   `main.rs` hands the pool (`std::env::current_dir()`), because
///   `pathToFileURL` absolutizes before building `rootUri` (measured:
///   `pathToFileURL('rel/sub')` → `file:///<cwd>/rel/sub`).
/// * A drive-relative value (`C:ws`, a disk prefix with no root) is absolutized
///   against that drive's root, which is what Node's `path.resolve` did on this
///   host (`resolve('C:ws') === 'C:\\ws'`). `PathBuf::join` would otherwise keep
///   the prefix and return the still-relative `C:ws`, which poisons both the
///   spawn cwd and `pathToFileURL` (it would emit `file:///C:ws`).
///
/// A root-only value (`\ws`, `/`) is *not* absolute to `Path::is_absolute`; its
/// `join` replaces everything after the current drive prefix, which is Node's
/// `path.resolve` behaviour (`resolve('/') === 'E:\\'` here), so it needs no
/// special case. `rootPath` stays the raw configured text — [`LspClient::initialize`]
/// reads it from the config, not from this function's result.
pub fn resolve_workspace_folder(config: &LspServerConfig, workspace_root: &Path) -> PathBuf {
    let Some(folder) = config
        .workspace_folder
        .as_deref()
        .filter(|folder| !folder.is_empty())
    else {
        return workspace_root.to_path_buf();
    };
    let path = Path::new(folder);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    #[cfg(windows)]
    if let Some(resolved) = resolve_drive_relative_folder(path) {
        return resolved;
    }
    workspace_root.join(path)
}

/// `path.resolve` for `C:tail`: the drive root plus the tail. Only a disk prefix
/// qualifies; `\\server\share` is already absolute and `C:/x` took the
/// `is_absolute` arm.
#[cfg(windows)]
fn resolve_drive_relative_folder(path: &Path) -> Option<PathBuf> {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    let mut resolved = PathBuf::from(format!("{}:\\", drive as char));
    for component in components {
        resolved.push(component.as_os_str());
    }
    Some(resolved)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LspClient {
    /// `start()` followed by the `initialize`/`initialized` handshake.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn start(
        name: &str,
        config: &LspServerConfig,
        workspace_root: &Path,
        diagnostics: Option<DiagnosticSink>,
    ) -> Result<Self> {
        Self::start_with_timeout(name, config, workspace_root, diagnostics, None)
    }

    /// [`LspClient::start`] with `startupTimeout` applied to the handshake.
    ///
    /// Legacy races `client.initialize(initParams)` against
    /// `withTimeout(…, config.startupTimeout, "LSP server '<name>' timed out
    /// after <ms>ms during initialization")` (`LSPServerInstance.ts:239-248`).
    /// The deadline covers the entire handshake. Dropping the client tears down
    /// the server on failure, even when the peer is blocking a pipe write.
    pub fn start_with_timeout(
        name: &str,
        config: &LspServerConfig,
        workspace_root: &Path,
        diagnostics: Option<DiagnosticSink>,
        startup_timeout: Option<Duration>,
    ) -> Result<Self> {
        Self::start_with_wait(
            name,
            config,
            workspace_root,
            diagnostics,
            startup_timeout,
            RpcWait::new(None, &|| false),
        )
    }

    fn start_with_wait(
        name: &str,
        config: &LspServerConfig,
        workspace_root: &Path,
        diagnostics: Option<DiagnosticSink>,
        startup_timeout: Option<Duration>,
        wait: RpcWait<'_>,
    ) -> Result<Self> {
        wait.check(name)?;
        let folder = resolve_workspace_folder(config, workspace_root);
        let mut command = Command::new(&config.command);
        // Scrub inherited credentials before the explicit per-server env overlay.
        scrub_lsp_environment(&mut command);
        command
            .args(config.args.clone().unwrap_or_default())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = &config.env {
            for (key, value) in env {
                command.env(key, value);
            }
        }
        command.current_dir(&folder);
        #[cfg(windows)]
        {
            // `windowsHide: true` (`LSPClient.ts:103`) — CREATE_NO_WINDOW.
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        #[cfg(windows)]
        let (mut child, process_job) = {
            use crate::lifecycle::windows_process::JobHandle;
            let job = JobHandle::kill_on_close()
                .with_context(|| format!("LSP server {name} failed to create a process job"))?;
            let child = job
                .spawn_helper(
                    &mut command,
                    crate::lifecycle::windows_process::PROCESS_CREATE_NO_WINDOW,
                )
                .with_context(|| format!("LSP server {name} failed to start"))?;
            (child, Some(job))
        };
        #[cfg(not(windows))]
        let mut child = command
            .spawn()
            .with_context(|| format!("LSP server {name} failed to start"))?;
        let mut stdin = child
            .stdin
            .take()
            .context("LSP server process stdin not available")?;
        let stdout = child
            .stdout
            .take()
            .context("LSP server process stdio not available")?;
        if let Some(mut stderr) = child.stderr.take() {
            // Legacy pipes stderr into the debug log; draining it here keeps a
            // chatty server from blocking on a full pipe. The bytes are not
            // currently retained or surfaced, so discard them with a fixed
            // buffer instead of `read_to_end` growing a Vec for the lifetime
            // of a noisy server.
            thread::spawn(move || {
                let _ = drain_stderr(&mut stderr);
            });
        }
        // Only one write can be outstanding. Keep the blocking system call off
        // the thread responsible for enforcing the deadline and killing the peer.
        let (writer, writes) = mpsc::channel::<PendingWrite>();
        thread::spawn(move || {
            for write in writes {
                let result = stdin.write_all(&write.bytes).and_then(|_| stdin.flush());
                if write.done.send(result).is_err() {
                    break;
                }
            }
        });
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = FrameReader::new();
            let mut chunk = [0u8; 8192];
            let mut stdout = stdout;
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        let _ = sender.send(Ok(None));
                        return;
                    }
                    Ok(read) => {
                        reader.push(&chunk[..read]);
                        loop {
                            match reader.next_message(parse_rpc_message) {
                                Ok(Some(frame)) => {
                                    if sender.send(Ok(Some(frame))).is_err() {
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    let _ = sender.send(Err(error));
                                    return;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(anyhow!(error.to_string())));
                        return;
                    }
                }
            }
        });

        let mut client = LspClient {
            name: name.to_string(),
            child: Some(child),
            #[cfg(windows)]
            process_job,
            stdin: Some(writer),
            frames: receiver,
            next_id: 0,
            initialized: false,
            opened_files: HashSet::new(),
            capabilities: None,
            read_timeout: None,
            diagnostics,
            diagnostics_handler: PassiveDiagnosticsHandler::new(name),
            crash: None,
            saw_eof: false,
        };
        let handshake = wait.limited(startup_timeout);
        if let Err(error) = client.initialize(config, &folder, handshake) {
            if handshake.remaining().is_zero()
                && handshake.deadline != wait.deadline
                && let Some(ms) = startup_timeout
            {
                bail!(
                    "LSP server '{name}' timed out after {}ms during initialization",
                    ms.as_millis()
                );
            }
            return Err(error);
        }
        Ok(client)
    }

    /// Bound an entire exchange, including any intervening notifications.
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    /// Continue the instance's failure streak instead of the empty one
    /// [`LspClient::start`] created. [`LspServerInstance::start`] calls this on
    /// every client it spawns — including the one a `restart()` creates — which
    /// is what keeps `diagnosticFailures` alive across a restart, as legacy's map
    /// does (`passiveFeedback.ts:136-138`). The handler is rebuilt around the
    /// injected slot, so it is the one counter a push updates.
    pub fn with_diagnostic_failures(mut self, failures: DiagnosticFailureSlot) -> Self {
        self.diagnostics_handler =
            PassiveDiagnosticsHandler::new_with_failures(&self.name, failures);
        self
    }

    /// `LSPClient.isInitialized` (`:23`), which is what `isHealthy()` reads.
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// `LSPClient.capabilities` (`:80`).
    pub fn capabilities(&self) -> Option<&Value> {
        self.capabilities.as_ref()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The `initialize` request plus the `initialized` notification, carrying
    /// exactly the block `LSPServerInstance.start()` builds (`:167-237`) —
    /// including the deprecated `rootPath`/`rootUri` pair some servers still
    /// need and the deliberate `configuration: false`.
    fn initialize(
        &mut self,
        config: &LspServerConfig,
        folder: &Path,
        wait: RpcWait<'_>,
    ) -> Result<()> {
        let folder_text = folder.to_string_lossy().into_owned();
        let workspace_uri = path_to_file_url(&folder_text, cfg!(windows));
        // `rootPath: workspaceFolder` (`LSPServerInstance.ts:185`) is the value
        // as configured, verbatim — only `rootUri` goes through `pathToFileURL`,
        // which is where a relative folder becomes absolute. An empty string was
        // already treated as "not configured" by the caller.
        let root_path = config
            .workspace_folder
            .as_deref()
            .filter(|folder| !folder.is_empty())
            .unwrap_or(&folder_text);
        let folder_name = folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let params = Object::new()
            .set("processId", Json::Number(std::process::id().to_string()))
            .set(
                "initializationOptions",
                from_value(&config.initialization_options.clone().unwrap_or(json!({}))),
            )
            .set(
                "workspaceFolders",
                array([Object::new()
                    .set("uri", workspace_uri.as_str())
                    .set("name", folder_name.as_str())
                    .finish()]),
            )
            .set("rootPath", root_path)
            .set("rootUri", workspace_uri.as_str())
            .set("capabilities", from_value(&client_capabilities()))
            .finish();
        let result = self.raw_request("initialize", params, wait)?;
        self.capabilities = Some(
            result
                .get("capabilities")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        self.notify("initialized", &json!({}), wait)?;
        self.initialized = true;
        Ok(())
    }

    /// `sendNotification` (`:316-335`). Legacy swallows the failure (they are
    /// fire-and-forget); the manager's `openFile`/`changeFile` wrappers re-throw,
    /// so the error is returned and the caller decides.
    pub fn send_notification(&mut self, method: &str, params: &Value) -> Result<()> {
        self.notify(method, params, RpcWait::new(self.read_timeout, &|| false))
    }

    fn notify(&mut self, method: &str, params: &Value, wait: RpcWait<'_>) -> Result<()> {
        let message = Object::new()
            .set("jsonrpc", "2.0")
            .set("method", method)
            .set("params", from_value(params))
            .finish();
        self.write_frame(message, wait)?;
        if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
            match method {
                "textDocument/didOpen" => {
                    self.opened_files.insert(uri.to_owned());
                }
                "textDocument/didClose" => {
                    self.opened_files.remove(uri);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// `sendRequest` (`:289-314`). A `null` result stays `Value::Null`, which is
    /// how the legacy `!result` formatter branches get reached.
    pub fn send_request(
        &mut self,
        method: &str,
        params: &Value,
    ) -> std::result::Result<Value, LspRpcError> {
        self.send_request_with_wait(method, params, RpcWait::new(self.read_timeout, &|| false))
    }

    fn send_request_with_wait(
        &mut self,
        method: &str,
        params: &Value,
        wait: RpcWait<'_>,
    ) -> std::result::Result<Value, LspRpcError> {
        if !self.initialized {
            return Err(LspRpcError {
                code: None,
                message: "LSP server not initialized".to_string(),
            });
        }
        self.request(method, from_value(params), wait)
    }

    fn request(
        &mut self,
        method: &str,
        params: Json,
        wait: RpcWait<'_>,
    ) -> std::result::Result<Value, LspRpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let message = Object::new()
            .set("jsonrpc", "2.0")
            .set("id", Json::Number(id.to_string()))
            .set("method", method)
            .set("params", params)
            .finish();
        self.write_frame(message, wait)?;
        loop {
            let Some(mut value) = self.recv_frame(wait)? else {
                return Err(anyhow!("LSP server {} connection closed", self.name).into());
            };
            // The two directions have separate ID spaces. Even a matching ID
            // belongs to the peer when it accompanies a method.
            if value.get("method").is_some() {
                self.handle_pushed(&value, wait)?;
                continue;
            }
            if value.get("id").and_then(Value::as_i64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(LspRpcError {
                    code: error.get("code").and_then(Value::as_i64),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string(),
                });
            }
            if let Some(result) = value.get_mut("result") {
                return Ok(result.take());
            }
        }
    }

    /// Handshake errors bypass the request retry ladder.
    fn raw_request(&mut self, method: &str, params: Json, wait: RpcWait<'_>) -> Result<Value> {
        self.request(method, params, wait).map_err(|error| {
            if error.code.is_some() {
                anyhow!("LSP server {} request {method} failed: {error}", self.name)
            } else {
                anyhow!(error.message)
            }
        })
    }

    /// Anything that is not the reply being waited for: a server notification,
    /// or a server→client request.
    fn handle_pushed(&mut self, value: &Value, wait: RpcWait<'_>) -> Result<()> {
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        if method == "textDocument/publishDiagnostics" {
            self.accept_diagnostics(value.get("params"), wait)?;
        }
        if method == "workspace/configuration"
            && let Some(id) = value.get("id")
        {
            // `LSPServerManager.ts:127-134`: `params.items.map(() => null)`.
            let items = value
                .pointer("/params/items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let reply = Object::new()
                .set("jsonrpc", "2.0")
                .set("id", from_value(id))
                .set("result", Json::Array(vec![Json::Null; items]))
                .finish();
            self.write_frame(reply, wait)?;
        }
        Ok(())
    }

    /// The `passiveFeedback.ts` handler: hand the push to this server's
    /// [`PassiveDiagnosticsHandler`], which decides between the four outcomes
    /// (`InvalidParams`/`Empty` dropped uncounted, `Malformed` counted and
    /// isolated, `Deliverable` formatted + registered), records the streak in the
    /// instance's shared slot and emits legacy's log lines for whichever outcome
    /// it landed on. There is no second counter here: the handler's slot IS the
    /// instance's, so a restart does not clear it.
    fn accept_diagnostics(&mut self, params: Option<&Value>, wait: RpcWait<'_>) -> Result<()> {
        let Some(sink) = self.diagnostics.clone() else {
            return Ok(());
        };
        let mut registry = wait.lock(&sink, &self.name)?;
        route_publish_diagnostics(&mut self.diagnostics_handler, &mut registry, params);
        Ok(())
    }

    fn write_frame(&mut self, message: Json, wait: RpcWait<'_>) -> Result<()> {
        let stdin = self.stdin.as_ref().context("LSP client not started")?;
        let child = self.child.as_mut().context("LSP client not started")?;
        let bytes = encode_frame(&message.to_string_indent(0));
        wait.check(&self.name)?;
        let (done, written) = mpsc::channel();
        let result = stdin
            .send(PendingWrite { bytes, done })
            .map_err(|_| anyhow!("LSP server {} stdin write failed", self.name))
            .and_then(|()| wait.recv(&written, child, &self.name))
            .and_then(|io| {
                io.with_context(|| format!("LSP server {} stdin write failed", self.name))
            });
        if result.is_err() {
            // A cancelled or failed write may have put a partial frame on the
            // wire. That stream cannot safely carry a later request.
            self.terminate();
        }
        result
    }

    fn recv_frame(&mut self, wait: RpcWait<'_>) -> Result<Option<Value>> {
        let child = self.child.as_mut().context("LSP client not started")?;
        let frame = wait
            .recv(&self.frames, child, &self.name)
            .and_then(|result| result);
        match &frame {
            Err(_) if (wait.cancelled)() => self.terminate(),
            Err(_) if wait.remaining().is_zero() => {}
            Err(_) | Ok(None) => self.saw_eof = true,
            Ok(Some(_)) => {}
        }
        frame
    }

    /// The server process's exit, as far as the last observation can tell.
    ///
    /// `process.on('exit')` (`LSPClient.ts:156-166`) is asynchronous in Node: the
    /// handler fires whenever the child dies, with or without a request in
    /// flight, and records `crashError = "LSP server {name} crashed with exit
    /// code {code}"` for a non-zero code. There is no callback thread here, so
    /// the same verdict is reached by polling `try_wait` at the two points where
    /// the pipe could have gone quiet because the process left: a frame wait that
    /// ended in EOF, and the health check that decides whether a request may be
    /// sent. `Ok(())` means no exit has been observed.
    ///
    /// Only a non-zero status is a crash — legacy's `code !== 0 && code !== null`
    /// — so a server that exits 0 (or was killed by a signal, which `ExitStatus`
    /// reports separately) leaves the client merely uninitialized, exactly as
    /// legacy's handler does.
    pub fn observe_exit(&mut self) -> Result<()> {
        if let Some(message) = &self.crash {
            bail!("{message}");
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        // A closed stdout means the process is going away; give `try_wait` a
        // moment to see it so a crash surfaces as a crash rather than as a bare
        // "connection closed" with the instance still marked `running`.
        // Legacy gets this for free: the `exit` event arrives before the next
        // request is attempted.
        let mut waited = Duration::ZERO;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if self.saw_eof && waited < Duration::from_millis(250) => {
                    thread::sleep(Duration::from_millis(5));
                    waited += Duration::from_millis(5);
                }
                _ => break None,
            }
        };
        match status {
            Some(status) => {
                self.initialized = false;
                // `code` is `None` for a signal-terminated child, which legacy
                // also excludes from the crash path.
                if let Some(code) = status.code()
                    && code != 0
                {
                    let message = format!("LSP server {} crashed with exit code {code}", self.name);
                    self.crash = Some(message.clone());
                    bail!("{message}");
                }
                Ok(())
            }
            // Still running, or the status could not be read (already reaped by
            // `stop`); neither is a crash.
            None => Ok(()),
        }
    }

    /// Whether a non-zero exit has already been observed.
    pub fn has_crashed(&self) -> bool {
        self.crash.is_some()
    }

    /// `stop()` (`:373-445`): `shutdown` request, `exit` notification, always
    /// dispose, and a handshake failure re-thrown only after the child is gone.
    pub fn stop(self) -> Result<()> {
        self.stop_with_deadline(None)
    }

    /// [`LspClient::stop`] with the `shutdown` reply bounded. Legacy awaits the
    /// request with no timeout, but the plugin reload shuts the old manager down
    /// fire-and-forget (`manager.ts:250-256`) and the cleanup registry must not
    /// pin process exit on a wedged server, so those two callers pass a deadline.
    /// The child is killed either way once the deadline expires.
    pub fn stop_with_deadline(mut self, deadline: Option<Duration>) -> Result<()> {
        let timeout = match (self.read_timeout, deadline) {
            (Some(existing), Some(deadline)) => Some(existing.min(deadline)),
            (existing, deadline) => deadline.or(existing),
        };
        let wait = RpcWait::new(timeout, &|| false);
        if self.stdin.is_some() {
            self.raw_request("shutdown", Object::new().finish(), wait)?;
            self.notify("exit", &json!({}), wait)?;
            self.stdin.take();
        }
        // Allow the peer to consume `exit` within the original budget. Drop
        // kills and reaps it on every path, including a failed handshake.
        let grace = Instant::now() + wait.remaining().min(Duration::from_millis(250));
        if let Some(child) = self.child.as_mut() {
            while let Ok(None) = child.try_wait() {
                let remaining = grace.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }
        Ok(())
    }
}

/// Drain an LSP stderr pipe without retaining its output. Some language
/// servers can emit an unbounded amount of diagnostics; keeping a Vec here
/// would turn a deliberately ignored debug stream into unbounded memory use.
fn drain_stderr(reader: &mut impl Read) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod stderr_drain_tests {
    use super::drain_stderr;
    use std::io::{self, Read};

    struct RepeatingReader {
        remaining: usize,
        bytes_read: usize,
        largest_buffer: usize,
    }

    impl Read for RepeatingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.largest_buffer = self.largest_buffer.max(buffer.len());
            let count = self.remaining.min(buffer.len());
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn stderr_drain_consumes_large_stream_with_fixed_buffer() {
        let bytes = 128 * 1024 * 1024;
        let mut reader = RepeatingReader {
            remaining: bytes,
            bytes_read: 0,
            largest_buffer: 0,
        };

        drain_stderr(&mut reader).expect("synthetic stderr stream drains");

        assert_eq!(reader.bytes_read, bytes);
        assert_eq!(reader.remaining, 0);
        assert_eq!(reader.largest_buffer, 8192);
    }
}

/// The `clientCapabilities` block of `LSPServerInstance.ts:189-236`, verbatim —
/// including the `false`s, whose comments explain that claiming
/// `workspace/configuration` support would invite requests the client cannot
/// answer.
pub fn client_capabilities() -> Value {
    json!({
        "workspace": {
            "configuration": false,
            "workspaceFolders": false
        },
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false,
                "willSave": false,
                "willSaveWaitUntil": false,
                "didSave": true
            },
            "publishDiagnostics": {
                "relatedInformation": true,
                "tagSupport": { "valueSet": [1, 2] },
                "versionSupport": false,
                "codeDescriptionSupport": true,
                "dataSupport": false
            },
            "hover": {
                "dynamicRegistration": false,
                "contentFormat": ["markdown", "plaintext"]
            },
            "definition": {
                "dynamicRegistration": false,
                "linkSupport": true
            },
            "references": { "dynamicRegistration": false },
            "documentSymbol": {
                "dynamicRegistration": false,
                "hierarchicalDocumentSymbolSupport": true
            },
            "callHierarchy": { "dynamicRegistration": false }
        },
        "general": { "positionEncodings": ["utf-16"] }
    })
}

/// `typeof` over the values JSON-RPC can carry — the `Params type:` half of
/// `[PASSIVE DIAGNOSTICS] Handler invoked for {server}!` (`passiveFeedback.ts:164`).
fn js_typeof(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_) | Value::Object(_) | Value::Null) => "object",
    }
}

/// `params.uri` as the text legacy interpolates into its per-push log lines;
/// `undefined` when the key is absent, matching JS string interpolation.
fn uri_text(params: &Value) -> String {
    match params.get("uri") {
        Some(Value::String(uri)) => uri.clone(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    }
}

/// One `textDocument/publishDiagnostics` push, run through the ported
/// [`PassiveDiagnosticsHandler`] and logged the way `passiveFeedback.ts` logs
/// it.
///
/// The four outcomes are honoured as upstream splits them: a push with no
/// usable `uri`/`diagnostics` keys and a zero-diagnostic batch are dropped
/// without touching the failure counter; an off-shape push is counted and stays
/// isolated (it is never propagated, so one bad server cannot break the
/// notification loop); a deliverable batch is formatted and registered. The
/// three-strike warning comes from
/// [`crate::lsp_diagnostics::DiagnosticFailureTracker::warning_message`] and
/// goes to the same debug log legacy uses (`passiveFeedback.ts:242-246`).
///
/// A successful registration clears the server's streak through the same shared
/// entry a failure increments. That entry is the instance's
/// [`crate::lsp_diagnostics::DiagnosticFailureSlot`]: legacy's
/// `diagnosticFailures` map is created once in `registerLSPNotificationHandlers`
/// and shared by every handler invocation, so the count keeps climbing across a
/// `restart()` and the first failure after one warns "failed 4 times", not
/// "failed 1 time". There is no second recording step here — the handler's slot
/// IS the session's.
fn route_publish_diagnostics(
    handler: &mut PassiveDiagnosticsHandler,
    registry: &mut LspDiagnosticRegistry,
    params: Option<&Value>,
) -> NotificationOutcome {
    use crate::diagnostics::{DebugLogLevel, log_for_debugging};

    let server = handler.server_name().to_string();
    let params_typeof = js_typeof(params);
    // Bound first: a borrowed `Value::Null` temporary inside the `unwrap_or`
    // call would end with this statement, not with the function.
    let null = Value::Null;
    let params = params.unwrap_or(&null);
    log_for_debugging(
        &format!(
            "[PASSIVE DIAGNOSTICS] Handler invoked for {server}! Params type: {params_typeof}"
        ),
        DebugLogLevel::Debug,
    );

    // The handler records into the instance's shared slot and derives the warning
    // from that same count, so this call is the whole state change for one push.
    let outcome = handler.handle(params, registry, resolve_diagnostic_uri);
    match &outcome {
        NotificationOutcome::InvalidParams => {
            // `logError(new Error(...))`, then the raw-params debug line.
            crate::error_log::log_error(&format!(
                "LSP server {server} sent invalid diagnostic params (missing uri or diagnostics)"
            ));
            log_for_debugging(
                &format!("Invalid diagnostic params from {server}: {params}"),
                DebugLogLevel::Debug,
            );
        }
        NotificationOutcome::SkippedEmpty => {
            // Legacy logs the received-count line before the empty check, then
            // the skip line; `Empty` means that count is unconditionally zero.
            log_for_debugging(
                &format!(
                    "Received diagnostics from {server}: 0 diagnostic(s) for {}",
                    uri_text(params)
                ),
                DebugLogLevel::Debug,
            );
            log_for_debugging(
                &format!(
                    "Skipping empty diagnostics from {server} for {}",
                    uri_text(params)
                ),
                DebugLogLevel::Debug,
            );
        }
        NotificationOutcome::Failed { error, warning } => {
            // The outer catch: counted and isolated, never re-thrown.
            crate::error_log::log_error(error);
            log_for_debugging(
                &format!("Unexpected error processing diagnostics from {server}: {error}"),
                DebugLogLevel::Debug,
            );
            if let Some(warning) = warning {
                log_for_debugging(warning, DebugLogLevel::Debug);
            }
        }
        NotificationOutcome::Registered { diagnostics, .. } => {
            log_for_debugging(
                &format!(
                    "Received diagnostics from {server}: {diagnostics} diagnostic(s) for {}",
                    uri_text(params)
                ),
                DebugLogLevel::Debug,
            );
            if let Some(line) = outcome.registered_log_line(&server) {
                log_for_debugging(&line, DebugLogLevel::Debug);
            }
        }
    }
    outcome
}

/// The two lines legacy writes once the registration loop finishes
/// (`passiveFeedback.ts:305-319`): `logError` for a partial pass, then the
/// `logForDebugging` summary — success and partial share one call site because
/// [`HandlerRegistration::summary`] already picks the branch.
fn report_registration(registration: &HandlerRegistration) {
    if let Some(error) = registration.aggregate_error() {
        crate::error_log::log_error(&error);
    }
    crate::diagnostics::log_for_debugging(
        &registration.summary(),
        crate::diagnostics::DebugLogLevel::Debug,
    );
}

// ============================================================================
// Instance + pool — LSPServerInstance.ts, LSPServerManager.ts, manager.ts
// ============================================================================

/// `createLSPServerInstance`: one config, a lazily started client and the state
/// machine around it.
pub struct LspServerInstance {
    pub name: String,
    pub config: LspServerConfig,
    state: ServerState,
    client: Option<LspClient>,
    last_error: Option<String>,
    /// Only `restart()` reads this, and `restart()` has no caller yet (legacy
    /// exposes it and nothing in `src/` invokes it either — the crash path bumps
    /// `crash_recovery_count` instead). Kept so a `restart` port drops in without
    /// re-deriving the cap semantics.
    #[allow(dead_code)]
    restart_count: u32,
    crash_recovery_count: u32,
    workspace_root: PathBuf,
    /// `diagnosticFailures.get(serverName)` (`passiveFeedback.ts:136-138`): this
    /// server's consecutive-failure streak and the error that ended it. Owned
    /// here, not by a client, so `restart()` and the crash-recovery `start()`
    /// path hand the same slot to the replacement client instead of starting the
    /// count over. The client's handler records into this same slot
    /// ([`LspClient::with_diagnostic_failures`]), so a push updates exactly one
    /// counter and this snapshot cannot drift from what the handler reads.
    diagnostic_failures: DiagnosticFailureSlot,
    /// Test seam: `Some(zero)` collapses the ContentModified backoff so a retry
    /// ladder is exercisable without sleeping 3.5 s.
    retry_delay: Option<Duration>,
    read_timeout: Option<Duration>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LspServerInstance {
    pub fn new(name: &str, config: LspServerConfig, workspace_root: &Path) -> Self {
        LspServerInstance {
            name: name.to_string(),
            config,
            state: ServerState::Stopped,
            client: None,
            last_error: None,
            restart_count: 0,
            crash_recovery_count: 0,
            workspace_root: workspace_root.to_path_buf(),
            diagnostic_failures: new_diagnostic_failure_slot(),
            retry_delay: None,
            read_timeout: None,
        }
    }

    /// Bound the frame wait and collapse the retry backoff for tests.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_test_timing(mut self) -> Self {
        self.retry_delay = Some(Duration::from_millis(0));
        self.read_timeout = Some(Duration::from_secs(30));
        self
    }

    /// `instance.state`.
    pub fn state(&self) -> ServerState {
        self.state
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// `diagnosticFailures.get(serverName)` as the session sees it: a snapshot of
    /// this server's streak, including what a `restart()` preserved. This is the
    /// map `HandlerRegistrationResult` hands back for monitoring
    /// (`passiveFeedback.ts:113`), except that it is owned by the instance so it
    /// is still there after the client behind it was replaced.
    #[allow(dead_code)] // tests and monitoring read the streak; no production caller yet
    pub fn diagnostic_failures(&self) -> DiagnosticFailureTracker {
        self.diagnostic_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn restart_count(&self) -> u32 {
        self.restart_count
    }

    /// `crashRecoveryCount` (`LSPServerInstance.ts:117`): incremented by the
    /// crash callback, reset by a successful `start()`, and the cap `start()`
    /// enforces.
    pub fn crash_recovery_count(&self) -> u32 {
        self.crash_recovery_count
    }

    /// `isHealthy()` (`:338-340`): running **and** the client finished
    /// initializing.
    pub fn is_healthy(&self) -> bool {
        self.state == ServerState::Running
            && self
                .client
                .as_ref()
                .is_some_and(|client| client.is_initialized())
    }

    /// `start()`: `stopped|error → starting → running`, with the crash-recovery
    /// cap checked first (`:135-161`).
    pub fn start(&mut self, diagnostics: Option<DiagnosticSink>) -> Result<()> {
        self.start_with_wait(diagnostics, RpcWait::new(None, &|| false))
    }

    fn start_with_wait(
        &mut self,
        diagnostics: Option<DiagnosticSink>,
        wait: RpcWait<'_>,
    ) -> Result<()> {
        if self.state == ServerState::Running || self.state == ServerState::Starting {
            return Ok(());
        }
        let max_restarts = self.config.max_restarts.unwrap_or(DEFAULT_MAX_RESTARTS);
        if self.state == ServerState::Error && self.crash_recovery_count > max_restarts {
            let message = format!(
                "LSP server '{}' exceeded max crash recovery attempts ({max_restarts})",
                self.name
            );
            self.last_error = Some(message.clone());
            bail!(message);
        }
        self.state = ServerState::Starting;
        let startup_timeout = self.config.startup_timeout.map(Duration::from_millis);
        match LspClient::start_with_wait(
            &self.name,
            &self.config,
            &self.workspace_root,
            diagnostics,
            startup_timeout,
            wait,
        ) {
            Ok(client) => {
                let client = client.with_diagnostic_failures(Arc::clone(&self.diagnostic_failures));
                let client = match self.read_timeout {
                    Some(timeout) => client.with_read_timeout(timeout),
                    None => client,
                };
                self.client = Some(client);
                self.state = ServerState::Running;
                self.crash_recovery_count = 0;
                self.last_error = None;
                Ok(())
            }
            Err(error) => {
                // Legacy's catch (`LSPServerInstance.ts:252-262`) sets the state,
                // records the error and re-throws — and nothing more. The
                // crash-recovery counter is bumped by the crash callback alone
                // (`:121-125`), so a config that simply cannot spawn must not
                // consume the restart budget that path is capped by.
                self.state = ServerState::Error;
                self.last_error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Poll the child for an exit and apply `onCrash`'s effect
    /// (`LSPServerInstance.ts:121-125`): a non-zero exit moves an instance that
    /// still believed it was running to `error`, records the crash text as
    /// `lastError`, and increments `crashRecoveryCount` — which is what makes
    /// the next `ensureServerStarted` restart it, and what the cap in `start()`
    /// then bounds.
    ///
    /// Returns `true` when a crash was observed on this call. The caller is
    /// the request and notification paths, so a crash is noticed on first use
    /// afterwards rather than only when the pipe finally errors.
    pub fn observe_crash(&mut self) -> bool {
        let Some(client) = self.client.as_mut() else {
            return false;
        };
        if let Err(error) = client.observe_exit() {
            self.state = ServerState::Error;
            self.last_error = Some(error.to_string());
            self.crash_recovery_count += 1;
            self.client.take();
            return true;
        }
        // A clean exit, closed pipe or locally cancelled exchange also ends the
        // session, but only non-zero exits consume the crash recovery budget.
        if !client.is_initialized() || client.saw_eof {
            self.state = ServerState::Stopped;
            self.client.take();
        }
        false
    }

    /// `stop()` (`:274-290`). The state split is legacy's: a clean handshake
    /// lands on `stopped`, a failed one lands on `error` and records the error
    /// before re-throwing — which is what makes `is_healthy()` false afterwards.
    pub fn stop(&mut self) -> Result<()> {
        self.stop_with_deadline(None)
    }

    /// [`LspServerInstance::stop`] with the `shutdown` handshake bounded; see
    /// [`LspClient::stop_with_deadline`].
    pub fn stop_with_deadline(&mut self, deadline: Option<Duration>) -> Result<()> {
        if self.state == ServerState::Stopped || self.state == ServerState::Stopping {
            return Ok(());
        }
        self.state = ServerState::Stopping;
        let result = match self.client.take() {
            Some(client) => client.stop_with_deadline(deadline),
            None => Ok(()),
        };
        match &result {
            Ok(()) => self.state = ServerState::Stopped,
            Err(error) => {
                self.state = ServerState::Error;
                self.last_error = Some(error.to_string());
            }
        }
        result
    }

    /// `restart()` (`:300-331`): stop, count, enforce the cap, start again. The
    /// counter is shared with the crash-recovery path only in the sense that both
    /// compare against `maxRestarts`; legacy increments `restartCount` here and
    /// `crashRecoveryCount` in the crash callback, so they stay separate.
    pub fn restart(&mut self, diagnostics: Option<DiagnosticSink>) -> Result<()> {
        if let Err(error) = self.stop() {
            let message = format!(
                "Failed to stop LSP server '{}' during restart: {error}",
                self.name
            );
            self.last_error = Some(message.clone());
            bail!(message);
        }
        self.restart_count += 1;
        let max_restarts = self.config.max_restarts.unwrap_or(DEFAULT_MAX_RESTARTS);
        if self.restart_count > max_restarts {
            let message = format!(
                "Max restart attempts ({max_restarts}) exceeded for server '{}'",
                self.name
            );
            self.last_error = Some(message.clone());
            bail!(message);
        }
        self.start(diagnostics).map_err(|error| {
            let message = format!(
                "Failed to start LSP server '{}' during restart (attempt {}/{max_restarts}): {error}",
                self.name, self.restart_count
            );
            self.last_error = Some(message.clone());
            anyhow!(message)
        })
    }

    /// `sendRequest` with the ContentModified ladder (`:355-410`). Both message
    /// texts are legacy's verbatim.
    pub fn send_request(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.send_request_with_wait(method, params, RpcWait::new(self.read_timeout, &|| false))
    }

    fn send_request_with_wait(
        &mut self,
        method: &str,
        params: &Value,
        wait: RpcWait<'_>,
    ) -> Result<Value> {
        // The crash callback has already run by now under legacy — it is an
        // event handler, not a poll — so the health check below would have seen
        // `state === 'error'`. Polling first reproduces that ordering.
        self.observe_crash();
        if !self.is_healthy() {
            let suffix = match &self.last_error {
                Some(error) => format!(", last error: {error}"),
                None => String::new(),
            };
            bail!(
                "Cannot send request to LSP server '{}': server is {}{suffix}",
                self.name,
                self.state.as_str()
            );
        }
        let mut last: Option<LspRpcError> = None;
        let wait = wait.limited(self.read_timeout);
        for attempt in 0..=MAX_RETRIES_FOR_TRANSIENT_ERRORS {
            wait.check(&self.name)?;
            let client = self.client.as_mut().context("LSP client not started")?;
            match client.send_request_with_wait(method, params, wait) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    // The peer may still be waiting on an interrupted exchange.
                    // Leave a completed ContentModified reply reusable during backoff.
                    if error.code.is_none() && ((wait.cancelled)() || wait.remaining().is_zero()) {
                        client.terminate();
                    }
                    let transient = error.code == Some(LSP_ERROR_CONTENT_MODIFIED);
                    last = Some(error);
                    if transient && attempt < MAX_RETRIES_FOR_TRANSIENT_ERRORS {
                        let delay = self.retry_delay.unwrap_or_else(|| {
                            Duration::from_millis(RETRY_BASE_DELAY_MS << attempt)
                        });
                        let until = Instant::now() + delay;
                        while let Some(remaining) = until.checked_duration_since(Instant::now()) {
                            thread::sleep(remaining.min(wait.check(&self.name)?));
                        }
                        continue;
                    }
                    break;
                }
            }
        }
        bail!(
            "LSP request '{method}' failed for server '{}': {}",
            self.name,
            last.map(|error| error.message)
                .unwrap_or_else(|| "unknown error".to_string())
        )
    }

    /// `sendNotification` (`:416-437`).
    pub fn send_notification(&mut self, method: &str, params: &Value) -> Result<()> {
        // Same ordering argument as `send_request`.
        self.send_notification_with_wait(method, params, RpcWait::new(self.read_timeout, &|| false))
    }

    fn send_notification_with_wait(
        &mut self,
        method: &str,
        params: &Value,
        wait: RpcWait<'_>,
    ) -> Result<()> {
        self.observe_crash();
        if !self.is_healthy() {
            bail!(
                "Cannot send notification to LSP server '{}': server is {}",
                self.name,
                self.state.as_str()
            );
        }
        let client = self.client.as_mut().context("LSP client not started")?;
        client
            .notify(method, params, wait.limited(client.read_timeout))
            .with_context(|| {
                format!(
                    "LSP notification '{method}' failed for server '{}': ",
                    self.name
                )
            })
    }

    /// The server's advertised capabilities, once initialized.
    pub fn capabilities(&self) -> Option<Value> {
        self.client
            .as_ref()
            .and_then(|client| client.capabilities().cloned())
    }
}

/// `createLSPServerManager()`: the extension→server routing table, lazily
/// started instances, and the opened-file bookkeeping.
pub struct LspServerPool {
    servers: Vec<LspServerInstance>,
    /// `extensionMap`: lowercased extension → server names in registration order.
    extension_map: HashMap<String, Vec<String>>,
    workspace_root: PathBuf,
    diagnostics: Option<DiagnosticSink>,
}

impl Default for LspServerPool {
    fn default() -> Self {
        LspServerPool {
            servers: Vec::new(),
            extension_map: HashMap::new(),
            workspace_root: PathBuf::new(),
            diagnostics: None,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LspServerPool {
    /// `initialize()`: validate and register each config, collecting per-server
    /// failures the way legacy does — a bad server is reported and skipped, it
    /// never aborts initialization.
    pub fn new(
        configs: &[(String, LspServerConfig)],
        workspace_root: &Path,
        diagnostics: Option<DiagnosticSink>,
    ) -> (Self, Vec<(String, String)>) {
        let mut pool = LspServerPool {
            servers: Vec::new(),
            extension_map: HashMap::new(),
            workspace_root: workspace_root.to_path_buf(),
            diagnostics,
        };
        let mut failures = Vec::new();
        for (name, config) in configs {
            if let Err(error) = validate_server_config(name, config) {
                failures.push((name.clone(), error.to_string()));
                continue;
            }
            for extension in config.extension_to_language.keys() {
                pool.extension_map
                    .entry(extension.to_lowercase())
                    .or_default()
                    .push(name.clone());
            }
            let instance = LspServerInstance::new(name, config.clone(), workspace_root);
            pool.servers.push(instance);
        }
        // `manager.ts:190`: legacy registers the passive diagnostics handlers
        // as soon as the manager's server table is final, over every configured
        // server. This is that point — `new` is the pool's `initialize()`, and
        // servers spawn lazily afterwards. Failures are per server and logged,
        // never thrown, so one broken entry cannot stop the others.
        report_registration(&pool.register_diagnostic_handlers());
        (pool, failures)
    }

    /// `registerLSPNotificationHandlers(manager)` (`passiveFeedback.ts:125-328`)
    /// as this pool sees it.
    ///
    /// Every configured server is [`NotificationCapability::OnNotification`]
    /// whenever the pool owns a diagnostics registry: in this build the handler
    /// is installed by handing the started client the sink
    /// ([`LspClient::start_with_timeout`]), so the capability exists before the
    /// first spawn. A pool built without a sink has nowhere to route a push —
    /// this port's `typeof serverInstance.onNotification !== 'function'` — so
    /// each server becomes its own registration error and the loop keeps going.
    pub fn register_diagnostic_handlers(&self) -> HandlerRegistration {
        let capability = if self.diagnostics.is_some() {
            NotificationCapability::OnNotification
        } else {
            NotificationCapability::NoOnNotificationMethod
        };
        let servers: Vec<(&str, NotificationCapability)> = self
            .servers
            .iter()
            .map(|instance| (instance.name.as_str(), capability))
            .collect();
        register_notification_handlers(&servers)
    }

    /// Test seam: bound the frame wait and collapse the ContentModified backoff
    /// on every registered instance, so a retry ladder is exercisable without
    /// sleeping 3.5 s.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_test_timing(mut self) -> Self {
        for instance in &mut self.servers {
            instance.retry_delay = Some(Duration::from_millis(0));
            instance.read_timeout = Some(Duration::from_secs(30));
        }
        self
    }

    /// Point pushed diagnostics at a registry.
    ///
    /// Registering here as well as in [`LspServerPool::new`] keeps the
    /// `manager.ts:190` invariant honest for a caller that builds the pool
    /// before the registry exists: the moment a sink appears, every server gets
    /// its handler and the pass is logged.
    pub fn set_diagnostics_sink(&mut self, sink: DiagnosticSink) {
        self.diagnostics = Some(sink);
        report_registration(&self.register_diagnostic_handlers());
    }

    pub fn server_count(&self) -> usize {
        self.servers.len()
    }

    /// The folder the pool was built for. Each instance carries its own copy (the
    /// `workspaceFolder` it hands to `initialize`); this is what a caller needs to
    /// resolve a relative `filePath` the way `expandPath` would.
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn server_names(&self) -> Vec<&str> {
        self.servers.iter().map(|s| s.name.as_str()).collect()
    }

    /// The servers registered for one extension (lowercased, `'.'` included).
    pub fn servers_for_extension(&self, extension: &str) -> Option<&[String]> {
        self.extension_map
            .get(&extension.to_lowercase())
            .map(Vec::as_slice)
    }

    pub fn state_of(&self, name: &str) -> Option<ServerState> {
        self.servers
            .iter()
            .find(|instance| instance.name == name)
            .map(LspServerInstance::state)
    }

    /// The crash-recovery counter the `start()` cap reads.
    pub fn crash_recovery_count_of(&self, name: &str) -> Option<u32> {
        self.servers
            .iter()
            .find(|instance| instance.name == name)
            .map(LspServerInstance::crash_recovery_count)
    }

    /// `isLspConnected()` (`manager.ts:100-110`): the manager exists, has at
    /// least one server, and at least one of them is not in the `error` state.
    pub fn is_lsp_connected(&self) -> bool {
        !self.servers.is_empty()
            && self
                .servers
                .iter()
                .any(|server| server.state() != ServerState::Error)
    }

    /// `getServerForFile(filePath)`: the first registered server whose
    /// `extensionToLanguage` claims the extension.
    pub fn server_name_for_file(&self, file_path: &str) -> Option<&str> {
        let extension = file_extension(file_path)?.to_lowercase();
        self.extension_map
            .get(&extension)
            .and_then(|names| names.first())
            .map(String::as_str)
    }

    /// `ensureServerStarted(filePath)`. `Ok(None)` means no server handles the
    /// type, which legacy reports as `undefined` and the tool turns into
    /// "No LSP server available for file type: …".
    pub fn ensure_server_started(&mut self, file_path: &str) -> Result<Option<String>> {
        Ok(self
            .ensure_started(file_path, RpcWait::new(None, &|| false))?
            .map(|index| self.servers[index].name.clone()))
    }

    fn server_index(&self, file_path: &str) -> Option<usize> {
        let name = self.server_name_for_file(file_path)?;
        self.servers.iter().position(|server| server.name == name)
    }

    fn ensure_started(&mut self, file_path: &str, wait: RpcWait<'_>) -> Result<Option<usize>> {
        let Some(index) = self.server_index(file_path) else {
            return Ok(None);
        };
        let server = &mut self.servers[index];
        server.observe_crash();
        if matches!(server.state(), ServerState::Stopped | ServerState::Error) {
            server
                .start_with_wait(self.diagnostics.clone(), wait)
                .with_context(|| format!("Failed to start LSP server for file {file_path}"))?;
        }
        Ok(Some(index))
    }

    /// `sendRequest(filePath, method, params)`.
    pub fn send_request(
        &mut self,
        file_path: &str,
        method: &str,
        params: &Value,
    ) -> Result<Option<Value>> {
        let Some(index) = self.ensure_started(file_path, RpcWait::new(None, &|| false))? else {
            return Ok(None);
        };
        Ok(Some(self.servers[index].send_request(method, params)?))
    }

    /// `openFile(filePath, content)`: start the routing server if needed, skip a
    /// file already open on it, else send `didOpen` and track the URI.
    pub fn open_file(&mut self, file_path: &str, content: &str) -> Result<()> {
        self.open_file_with_wait(file_path, content, RpcWait::new(None, &|| false))
    }

    fn open_file_with_wait(
        &mut self,
        file_path: &str,
        content: &str,
        wait: RpcWait<'_>,
    ) -> Result<()> {
        let Some(index) = self.ensure_started(file_path, wait)? else {
            return Ok(());
        };
        if self.is_file_open(file_path) {
            return Ok(());
        }
        let file_uri = self.file_uri(file_path);
        let extension = file_extension(file_path).unwrap_or_default().to_lowercase();
        let language_id = self.servers[index]
            .config
            .extension_to_language
            .get(&extension)
            .cloned()
            .unwrap_or_else(|| "plaintext".to_string());
        let params = json!({
            "textDocument": {
                "uri": file_uri,
                "languageId": language_id,
                "version": 1,
                "text": content,
            }
        });
        self.servers[index]
            .send_notification_with_wait("textDocument/didOpen", &params, wait)
            .with_context(|| format!("Failed to sync file open {file_path}"))
    }

    /// `isFileOpen(filePath)`.
    pub fn is_file_open(&self, file_path: &str) -> bool {
        self.server_index(file_path)
            .and_then(|index| self.servers[index].client.as_ref())
            .is_some_and(|client| {
                client.initialized && client.opened_files.contains(&self.file_uri(file_path))
            })
    }

    /// `changeFile(filePath, content)`: falls back to `openFile` when the server
    /// is not running or the file was never opened (`didChange` requires
    /// `didOpen` first).
    pub fn change_file(&mut self, file_path: &str, content: &str) -> Result<()> {
        let Some(index) = self.server_index(file_path) else {
            return Ok(());
        };
        self.servers[index].observe_crash();
        if !self.is_file_open(file_path) {
            return self.open_file(file_path, content);
        }
        let file_uri = self.file_uri(file_path);
        let params = json!({
            "textDocument": { "uri": file_uri, "version": 1 },
            "contentChanges": [{ "text": content }],
        });
        self.servers[index]
            .send_notification("textDocument/didChange", &params)
            .with_context(|| format!("Failed to sync file change {file_path}"))
    }

    /// `saveFile(filePath)` — only when the routing server is already running.
    pub fn save_file(&mut self, file_path: &str) -> Result<()> {
        let Some(index) = self.running_index(file_path)? else {
            return Ok(());
        };
        let file_uri = self.file_uri(file_path);
        let params = json!({ "textDocument": { "uri": file_uri } });
        self.servers[index]
            .send_notification("textDocument/didSave", &params)
            .with_context(|| format!("Failed to sync file save {file_path}"))
    }

    /// `closeFile(filePath)`, which un-tracks the file so it can be reopened.
    pub fn close_file(&mut self, file_path: &str) -> Result<()> {
        let Some(index) = self.running_index(file_path)? else {
            return Ok(());
        };
        let file_uri = self.file_uri(file_path);
        let params = json!({ "textDocument": { "uri": file_uri } });
        self.servers[index]
            .send_notification("textDocument/didClose", &params)
            .with_context(|| format!("Failed to sync file close {file_path}"))
    }

    /// `pathToFileURL(path.resolve(filePath)).href` — the `openedFiles` key.
    ///
    /// The `path.resolve` half matters: it makes a relative target absolute
    /// against the process cwd before it becomes a URI, so `a.ts` and the full
    /// path of the same file are tracked as one entry rather than two.
    pub fn file_uri(&self, file_path: &str) -> String {
        path_to_file_url(&self.resolve_path(file_path), cfg!(windows))
    }

    /// `path.resolve(filePath)` against this pool's workspace folder.
    pub fn resolve_path(&self, file_path: &str) -> String {
        let path = Path::new(file_path);
        if path.is_absolute() {
            return file_path.to_string();
        }
        self.workspace_root
            .join(path)
            .to_string_lossy()
            .into_owned()
    }

    /// `shutdown()`: stop every running or errored server, clear all state, then
    /// report the aggregate failure legacy throws.
    pub fn shutdown(&mut self) -> Result<()> {
        self.shutdown_with_deadline(None)
    }

    /// [`LspServerPool::shutdown`] with every `shutdown` handshake bounded.
    ///
    /// `/reload-plugins` replaces the pool the way
    /// `reinitializeLspServerManager()` does, and legacy does not await the old
    /// manager's shutdown (`manager.ts:250-256`: `void … .catch(…)`), while the
    /// process-exit cleanup must not hang on a server that never answers. Both
    /// pass [`DEFAULT_SHUTDOWN_DEADLINE`]; the child is killed when it expires and
    /// the aggregate failure is reported without deciding an exit code.
    pub fn shutdown_with_deadline(&mut self, deadline: Option<Duration>) -> Result<()> {
        let wait = RpcWait::new(deadline, &|| false);
        let mut errors: Vec<String> = Vec::new();
        let targets: Vec<usize> = self
            .servers
            .iter()
            .enumerate()
            .filter(|(_, server)| {
                matches!(server.state(), ServerState::Running | ServerState::Error)
            })
            .map(|(index, _)| index)
            .collect();
        for index in targets {
            if let Err(error) =
                self.servers[index].stop_with_deadline(deadline.map(|_| wait.remaining()))
            {
                errors.push(format!("{}: {error}", self.servers[index].name));
            }
        }
        self.servers.clear();
        self.extension_map.clear();
        if !errors.is_empty() {
            bail!(
                "Failed to stop {} LSP server(s): {}",
                errors.len(),
                errors.join("; ")
            );
        }
        Ok(())
    }

    fn running_index(&self, file_path: &str) -> Result<Option<usize>> {
        let Some(name) = self.server_name_for_file(file_path) else {
            return Ok(None);
        };
        Ok(self
            .servers
            .iter()
            .position(|instance| instance.name == name && instance.state() == ServerState::Running))
    }
}

/// `path.extname(filePath)`: the last dot of the basename onward; `''` for a
/// dotfile or a name with no dot (`path.extname('.gitignore') === ''`).
pub fn file_extension(file_path: &str) -> Option<&str> {
    let name = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    match name.rfind('.') {
        None | Some(0) => None,
        Some(index) => Some(&name[index..]),
    }
}

// ============================================================================
// The tool — validateInput, call, and the operation→method mapping
// ============================================================================

/// The `validateInput` result (`Tool.ts`'s `ValidationResult`): a rejection
/// carries the message and the `errorCode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Validation {
    Accept,
    Reject { message: String, error_code: u32 },
}

impl Validation {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_accept(&self) -> bool {
        matches!(self, Validation::Accept)
    }
}

/// `LSPTool.validateInput` (`:155-209`), in the same order:
/// 1. the discriminated-union parse (errorCode 3),
/// 2. the UNC short-circuit — filesystem calls are skipped for `\\`/`//` targets
///    to avoid the NTLM credential leak the comment calls out,
/// 3. missing file (errorCode 1), unreadable file (errorCode 4),
/// 4. not a regular file (errorCode 2).
///
/// `expand` supplies `expandPath`; `stat` supplies `fs.stat` so the port is
/// testable without touching a real filesystem.
pub fn validate_input<F, S>(input: &Value, expand: F, stat: S) -> Validation
where
    F: Fn(&str) -> PathBuf,
    S: Fn(&Path) -> std::io::Result<FileKind>,
{
    if let Err(message) = check_input_shape(input) {
        return Validation::Reject {
            message: format!("Invalid input: {message}"),
            error_code: 3,
        };
    }
    let file_path = input["filePath"].as_str().unwrap_or_default();
    let absolute = expand(file_path);
    let text = absolute.to_string_lossy().into_owned();
    if text.starts_with("\\\\") || text.starts_with("//") {
        return Validation::Accept;
    }
    match stat(&absolute) {
        Ok(kind) if kind == FileKind::File => Validation::Accept,
        Ok(_) => Validation::Reject {
            message: format!("Path is not a file: {file_path}"),
            error_code: 2,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Validation::Reject {
            message: format!("File does not exist: {file_path}"),
            error_code: 1,
        },
        Err(error) => Validation::Reject {
            message: format!("Cannot access file: {file_path}. {}", error),
            error_code: 4,
        },
    }
}

/// What [`validate_input`]'s injected stat needs: file vs. not-file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Other,
}

pub fn file_kind(path: &Path) -> std::io::Result<FileKind> {
    let metadata = std::fs::symlink_metadata(path)?;
    Ok(if metadata.is_file() {
        FileKind::File
    } else if metadata.is_dir() {
        FileKind::Directory
    } else {
        FileKind::Other
    })
}

/// The `lspToolInputSchema().safeParse(input)` step — the discriminated union,
/// which for this schema means: an object with exactly these four keys, a
/// recognised `operation`, and positive integers for `line`/`character`.
/// The message text is what zod's `error.message` renders as, joined the way
/// zod joins issues; callers only compare the prefix and the offending key.
pub fn check_input_shape(input: &Value) -> std::result::Result<(), String> {
    let Some(map) = input.as_object() else {
        return Err(
            "[\n  {\n    \"expected\": \"object\",\n    \"code\": \"invalid_type\"\n  }\n]"
                .to_string(),
        );
    };
    let mut issues: Vec<String> = Vec::new();
    let operation = map.get("operation");
    match operation.and_then(Value::as_str) {
        Some(operation) if is_valid_lsp_operation(operation) => {}
        Some(_) => issues.push(
            "  {\n    \"code\": \"invalid_value\",\n    \"path\": [\n      \"operation\"\n    ]\n  }"
                .to_string(),
        ),
        None => issues.push(type_issue("operation", "string", describe_json(operation))),
    }
    if !map.get("filePath").is_some_and(Value::is_string) {
        issues.push(type_issue(
            "filePath",
            "string",
            describe_json(map.get("filePath")),
        ));
    }
    for key in ["line", "character"] {
        let value = map.get(key);
        let ok = value
            .and_then(Value::as_f64)
            .is_some_and(|number| number.fract() == 0.0 && number > 0.0);
        if !ok {
            issues.push(type_issue(key, "number", describe_json(value)));
        }
    }
    for key in map.keys() {
        if !["operation", "filePath", "line", "character"].contains(&key.as_str()) {
            issues.push(format!(
                "  {{\n    \"code\": \"unrecognized_keys\",\n    \"keys\": [\n      \"{key}\"\n    ]\n  }}"
            ));
        }
    }
    for key in ["operation", "filePath", "line", "character"] {
        if !map.contains_key(key) {
            issues.push(format!(
                "  {{\n    \"code\": \"invalid_type\",\n  \"path\": [\n      \"{key}\"\n    ]\n  }}"
            ));
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(format!("[\n{}\n]", issues.join(",\n")))
    }
}

/// One zod `invalid_type` issue, formatted the way `error.message` lists it.
fn type_issue(key: &str, expected: &str, received: &str) -> String {
    format!(
        "  {{\n    \"expected\": \"{expected}\",\n    \"code\": \"invalid_type\",\n    \"path\": [\n      \"{key}\"\n    ],\n    \"message\": \"Expected {expected}, received {received}\"\n  }}"
    )
}

fn describe_json(value: Option<&Value>) -> &'static str {
    match value {
        None | Some(Value::Null) => "undefined",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// `getMethodAndParams` (`:427-513`): the operation→method table and the
/// 1-based → 0-based position conversion. `incomingCalls`/`outgoingCalls` map to
/// `prepareCallHierarchy`; the second leg is sent by [`call`].
///
/// `is_windows` is a parameter rather than a `cfg!` read so the URI a call
/// produces is pinned by the caller; on a host this is `pathToFileURL`'s own
/// platform behaviour, which is what [`CallContext::is_windows`] carries.
pub fn method_and_params(
    operation: &str,
    file_path: &str,
    line: i64,
    character: i64,
    is_windows: bool,
) -> (String, Value) {
    let uri = path_to_file_url(file_path, is_windows);
    let position = json!({ "line": line - 1, "character": character - 1 });
    let text_document = json!({ "uri": uri });
    let method = match operation {
        "goToDefinition" => "textDocument/definition",
        "findReferences" => "textDocument/references",
        "hover" => "textDocument/hover",
        "documentSymbol" => "textDocument/documentSymbol",
        "workspaceSymbol" => "workspace/symbol",
        "goToImplementation" => "textDocument/implementation",
        "prepareCallHierarchy" | "incomingCalls" | "outgoingCalls" => {
            "textDocument/prepareCallHierarchy"
        }
        other => other,
    }
    .to_string();
    let params = match operation {
        "findReferences" => json!({
            "textDocument": text_document,
            "position": position,
            "context": { "includeDeclaration": true }
        }),
        "documentSymbol" => json!({ "textDocument": text_document }),
        "workspaceSymbol" => json!({ "query": "" }),
        _ => json!({ "textDocument": text_document, "position": position }),
    };
    (method, params)
}

/// `isLocationLink` (`:616-618`).
pub fn is_location_link(item: &Value) -> bool {
    item.get("targetUri").is_some()
}

/// `toLocation` (`:623-631`): a `LocationLink` becomes a `Location` on
/// `targetUri` with `targetSelectionRange ?? targetRange`.
pub fn to_location(item: &Value) -> Value {
    if is_location_link(item) {
        let range = item
            .get("targetSelectionRange")
            .cloned()
            .unwrap_or_else(|| item.get("targetRange").cloned().unwrap_or(Value::Null));
        return json!({ "uri": item.get("targetUri").cloned().unwrap_or(Value::Null), "range": range });
    }
    item.clone()
}

/// `countSymbols` (`:518-526`): a `DocumentSymbol` tree counted with its
/// children.
pub fn count_symbols(symbols: &[Value]) -> usize {
    symbols
        .iter()
        .map(|symbol| {
            1 + symbol
                .get("children")
                .and_then(Value::as_array)
                // A closure, not the fn item, so `&Vec<Value>` derefs to `&[Value]`.
                .map(|children| count_symbols(children))
                .unwrap_or(0)
        })
        .sum()
}

/// `countUniqueFiles` (`:531-533`).
pub fn count_unique_files(locations: &[Value]) -> usize {
    let mut uris: Vec<&str> = Vec::new();
    for location in locations {
        if let Some(uri) = location.get("uri").and_then(Value::as_str) {
            if !uris.contains(&uri) {
                uris.push(uri);
            }
        }
    }
    uris.len()
}

fn unique_uris<'a>(items: impl Iterator<Item = &'a Value>, path: &[&str]) -> Vec<&'a str> {
    let mut uris: Vec<&str> = Vec::new();
    for item in items {
        let mut current = item;
        for key in path {
            current = match current.get(*key) {
                Some(value) => value,
                None => break,
            };
        }
        if let Some(uri) = current.as_str() {
            if !uris.contains(&uri) {
                uris.push(uri);
            }
        }
    }
    uris
}

/// `formatResult` (`:636-829`) — the per-operation formatter plus the
/// `resultCount`/`fileCount` the output object carries.
pub fn format_result(operation: &str, result: &Value, cwd: &str) -> FormattedResult {
    let as_array = |value: &Value| -> Vec<Value> {
        value.as_array().cloned().unwrap_or_else(|| {
            if value.is_null() {
                Vec::new()
            } else {
                vec![value.clone()]
            }
        })
    };
    match operation {
        "goToDefinition" | "goToImplementation" => {
            let raw = as_array(result);
            let locations: Vec<Value> = raw.iter().map(to_location).collect();
            let valid: Vec<Value> = locations
                .into_iter()
                .filter(|location| location.get("uri").is_some_and(|uri| !uri.is_null()))
                .collect();
            let file_count = count_unique_files(&valid);
            FormattedResult {
                formatted: format_go_to_definition_result(result, Some(cwd)),
                result_count: valid.len(),
                file_count,
            }
        }
        "findReferences" => {
            let items = result.as_array().cloned().unwrap_or_default();
            let valid: Vec<Value> = items
                .into_iter()
                .filter(|location| location.get("uri").is_some_and(|uri| !uri.is_null()))
                .collect();
            let file_count = count_unique_files(&valid);
            FormattedResult {
                formatted: format_find_references_result(result, Some(cwd)),
                result_count: valid.len(),
                file_count,
            }
        }
        "hover" => FormattedResult {
            formatted: format_hover_result(result, Some(cwd)),
            result_count: usize::from(!result.is_null()),
            file_count: usize::from(!result.is_null()),
        },
        "documentSymbol" => {
            let symbols = result.as_array().cloned().unwrap_or_default();
            // DocumentSymbol carries `range`, SymbolInformation carries
            // `location`; the first element decides, as in legacy.
            let count = match symbols.first() {
                Some(first) if first.get("range").is_some() => count_symbols(&symbols),
                _ => symbols.len(),
            };
            FormattedResult {
                formatted: format_document_symbol_result(result, Some(cwd)),
                result_count: count,
                file_count: usize::from(!symbols.is_empty()),
            }
        }
        "workspaceSymbol" => {
            let symbols = result.as_array().cloned().unwrap_or_default();
            let valid: Vec<Value> = symbols
                .into_iter()
                .filter(|symbol| {
                    symbol
                        .pointer("/location/uri")
                        .is_some_and(|uri| !uri.is_null())
                })
                .collect();
            let locations: Vec<Value> = valid
                .iter()
                .filter_map(|symbol| symbol.get("location"))
                .cloned()
                .collect();
            FormattedResult {
                formatted: format_workspace_symbol_result(result, Some(cwd)),
                result_count: valid.len(),
                file_count: count_unique_files(&locations),
            }
        }
        "prepareCallHierarchy" => {
            let items = result.as_array().cloned().unwrap_or_default();
            FormattedResult {
                formatted: format_prepare_call_hierarchy_result(result, Some(cwd)),
                result_count: items.len(),
                file_count: if items.is_empty() {
                    0
                } else {
                    unique_uris(items.iter(), &["uri"]).len()
                },
            }
        }
        "incomingCalls" => {
            let calls = result.as_array().cloned().unwrap_or_default();
            FormattedResult {
                formatted: format_incoming_calls_result(result, Some(cwd)),
                result_count: calls.len(),
                file_count: if calls.is_empty() {
                    0
                } else {
                    unique_uris(calls.iter(), &["from", "uri"]).len()
                },
            }
        }
        "outgoingCalls" => {
            let calls = result.as_array().cloned().unwrap_or_default();
            FormattedResult {
                formatted: format_outgoing_calls_result(result, Some(cwd)),
                result_count: calls.len(),
                file_count: if calls.is_empty() {
                    0
                } else {
                    unique_uris(calls.iter(), &["to", "uri"]).len()
                },
            }
        }
        _ => FormattedResult {
            formatted: String::new(),
            result_count: 0,
            file_count: 0,
        },
    }
}

/// The `{formatted, resultCount, fileCount}` triple `formatResult` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedResult {
    pub formatted: String,
    pub result_count: usize,
    pub file_count: usize,
}

/// The `Output` object (`LSPTool.ts:89-121`). `resultCount`/`fileCount` are
/// `.optional()`, and the early-return paths (no manager, file too large, no
/// server, error) omit them entirely, so `None` drops the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspOutput {
    pub operation: String,
    pub result: String,
    pub file_path: String,
    pub result_count: Option<usize>,
    pub file_count: Option<usize>,
}

impl LspOutput {
    /// `JSON.stringify` of the output — what a structured-output caller wants.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("operation".into(), json!(self.operation));
        map.insert("result".into(), json!(self.result));
        map.insert("filePath".into(), json!(self.file_path));
        if let Some(count) = self.result_count {
            map.insert("resultCount".into(), json!(count));
        }
        if let Some(count) = self.file_count {
            map.insert("fileCount".into(), json!(count));
        }
        Value::Object(map)
    }

    /// `mapToolResultToToolResultBlockParam` (`:415-421`) puts `output.result`
    /// in the tool_result content, so that string is what the executor returns.
    pub fn tool_result_content(&self) -> String {
        self.result.clone()
    }
}

/// Everything [`call`] needs out of the process, as data: so the tool path is
/// testable without a real server, a real cwd or a real git.
pub struct CallContext<'a> {
    pub cwd: &'a Path,
    pub is_windows: bool,
    /// `expandPath`.
    pub expand: &'a dyn Fn(&str) -> PathBuf,
    /// `git check-ignore` over a batch of paths, returning the ignored ones.
    /// `None` result models a non-zero exit (nothing ignored / not a repo).
    pub check_ignore: &'a dyn Fn(&[String], &Path) -> Option<Vec<String>>,
}

/// `LSPTool.call` (`:224-414`), driven against an already-built pool.
/// `Ok(None)` is legacy's `manager === undefined` branch.
pub fn call(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    context: &CallContext<'_>,
) -> Result<LspOutput> {
    call_with_wait(
        pool,
        input,
        context,
        RpcWait::new(Some(LSP_CALL_TIMEOUT), &|| false),
    )
}

fn call_with_wait(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    context: &CallContext<'_>,
    wait: RpcWait<'_>,
) -> Result<LspOutput> {
    let operation = input["operation"].as_str().unwrap_or_default().to_string();
    let file_path = input["filePath"].as_str().unwrap_or_default().to_string();
    let line = input["line"].as_f64().unwrap_or(1.0) as i64;
    let character = input["character"].as_f64().unwrap_or(1.0) as i64;
    let absolute = (context.expand)(&file_path);
    let absolute_text = absolute.to_string_lossy().into_owned();

    let Some(pool) = pool else {
        // `logError('LSP server manager not initialized when tool was called')`
        return Ok(LspOutput {
            operation,
            result: "LSP server manager not initialized. This may indicate a startup issue."
                .to_string(),
            file_path,
            result_count: None,
            file_count: None,
        });
    };

    let (method, params) = method_and_params(
        &operation,
        &absolute_text,
        line,
        character,
        context.is_windows,
    );
    // Poll before consulting the live connection's opened documents. Once
    // opened, keep both legs of a call on that same connection.
    let routed = pool.server_index(&absolute_text);
    if let Some(index) = routed {
        pool.servers[index].observe_crash();
    }
    let outcome = (|| -> Result<LspOutput> {
        // Ensure the file is open before any request: servers require `didOpen`,
        // and the read is skipped when the pool already tracks the file.
        if !pool.is_file_open(&absolute_text) {
            let file = std::fs::File::open(&absolute).map_err(|error| {
                // Node's `open(absolutePath, 'r')` rejects with an ENOENT whose
                // `message` names the path; `Error performing …: {err.message}`
                // interpolates exactly that, so build it rather than wrapping.
                if error.kind() == std::io::ErrorKind::NotFound {
                    anyhow!("ENOENT: no such file or directory, open '{absolute_text}'")
                } else {
                    anyhow!("{error}: {absolute_text}")
                }
            })?;
            let metadata = file.metadata().map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    anyhow!("ENOENT: no such file or directory, open '{absolute_text}'")
                } else {
                    anyhow!("{error}: {absolute_text}")
                }
            })?;
            let content = match read_lsp_document(file, metadata.len(), &absolute_text)? {
                LspDocumentRead::Content(content) => content,
                LspDocumentRead::TooLarge(size) => {
                    return Ok(LspOutput {
                        operation: operation.clone(),
                        result: format!(
                            "File too large for LSP analysis ({}MB exceeds 10MB limit)",
                            (size as f64 / 1_000_000.0).ceil() as u64
                        ),
                        file_path: file_path.clone(),
                        result_count: None,
                        file_count: None,
                    });
                }
            };
            pool.open_file_with_wait(&absolute_text, &content, wait)?;
        }

        let Some(index) = routed else {
            return Ok(LspOutput {
                operation: operation.clone(),
                result: format!(
                    "No LSP server available for file type: {}",
                    // `path.extname(absolutePath)` — NOT lowercased, unlike
                    // the routing key in the manager.
                    file_extension(&absolute_text).unwrap_or_default()
                ),
                file_path: file_path.clone(),
                result_count: None,
                file_count: None,
            });
        };
        let server = &mut pool.servers[index];
        let mut result = server.send_request_with_wait(&method, &params, wait)?;

        // incomingCalls/outgoingCalls are two-legged: the first request returned
        // CallHierarchyItem(s); feed the first one into the real call request.
        if operation == "incomingCalls" || operation == "outgoingCalls" {
            let items = result.as_array().cloned().unwrap_or_default();
            if items.is_empty() {
                return Ok(LspOutput {
                    operation: operation.clone(),
                    result: "No call hierarchy item found at this position".to_string(),
                    file_path: file_path.clone(),
                    result_count: Some(0),
                    file_count: Some(0),
                });
            }
            let second = if operation == "incomingCalls" {
                "callHierarchy/incomingCalls"
            } else {
                "callHierarchy/outgoingCalls"
            };
            result = server.send_request_with_wait(second, &json!({ "item": items[0] }), wait)?;
        }

        // Drop gitignored locations from the four location-bearing operations.
        if matches!(
            operation.as_str(),
            "findReferences" | "goToDefinition" | "goToImplementation" | "workspaceSymbol"
        ) {
            if let Some(items) = result.as_array() {
                let filtered = filter_git_ignored_with_wait(items, &operation, context, wait)?;
                wait.check("git check-ignore")?;
                result = Value::Array(filtered);
            }
        }

        let formatted = format_result(&operation, &result, &context.cwd.to_string_lossy());
        Ok(LspOutput {
            operation: operation.clone(),
            result: formatted.formatted,
            file_path: file_path.clone(),
            result_count: Some(formatted.result_count),
            file_count: Some(formatted.file_count),
        })
    })();

    if outcome.is_err()
        && let Some(index) = routed
    {
        pool.servers[index].observe_crash();
    }
    if (wait.cancelled)() {
        bail!("tool execution cancelled");
    }
    match outcome {
        Ok(output) => Ok(output),
        Err(error) => {
            // `logError('LSP tool request failed for …')` then the output text.
            let text = format!("Error performing {operation}: {}", message_chain(&error));
            Ok(LspOutput {
                operation,
                result: text,
                file_path,
                result_count: None,
                file_count: None,
            })
        }
    }
}

/// `err.message` for a thrown value — the root cause, without anyhow's context
/// chain, which is what legacy interpolates.
fn message_chain(error: &anyhow::Error) -> String {
    error
        .chain()
        .last()
        .map(ToString::to_string)
        .unwrap_or_else(|| error.to_string())
}

/// The URI legacy reads one result item's location from: `location.uri` for a
/// `SymbolInformation`, `targetUri` for a `LocationLink`, `uri` for a `Location`.
/// `None` is the `!loc.uri` case, which the filter keeps rather than dropping.
fn item_location_uri<'a>(item: &'a Value, operation: &str) -> Option<&'a str> {
    if operation == "workspaceSymbol" {
        return item.pointer("/location/uri").and_then(Value::as_str);
    }
    item.pointer("/targetUri")
        .or(item.pointer("/uri"))
        .and_then(Value::as_str)
}

/// `filterGitIgnoredLocations` (`:556-611`): unique paths from the URIs,
/// `git check-ignore` in batches of 50, then drop the items whose path came back
/// ignored. An item with no URI survives, because the predicate is
/// `!filePath || !ignored.has(filePath)`.
pub fn filter_git_ignored(
    items: &[Value],
    operation: &str,
    context: &CallContext<'_>,
) -> Result<Vec<Value>> {
    filter_git_ignored_with_wait(items, operation, context, RpcWait::new(None, &|| false))
}

fn filter_git_ignored_with_wait(
    items: &[Value],
    operation: &str,
    context: &CallContext<'_>,
    wait: RpcWait<'_>,
) -> Result<Vec<Value>> {
    // Keep the first occurrence of each decoded path in wire order. Set
    // membership avoids a quadratic scan while the shared pool is locked.
    let mut resolved = Vec::with_capacity(items.len());
    for chunk in items.chunks(256) {
        wait.check("git check-ignore")?;
        resolved.extend(
            chunk
                .iter()
                .map(|item| item_location_uri(item, operation).map(uri_to_file_path_loose)),
        );
    }
    let mut seen = HashSet::new();
    let mut unique_paths = Vec::new();
    for paths in resolved.chunks(256) {
        wait.check("git check-ignore")?;
        for path in paths.iter().flatten() {
            if seen.insert(path) {
                unique_paths.push(path.clone());
            }
        }
    }
    let mut ignored = HashSet::new();
    for batch in unique_paths.chunks(50) {
        wait.check("git check-ignore")?;
        if let Some(paths) = (context.check_ignore)(batch, context.cwd) {
            for path in paths {
                let trimmed = path.trim();
                if !trimmed.is_empty() {
                    ignored.insert(trimmed.to_string());
                }
            }
        }
    }
    let mut filtered = Vec::with_capacity(items.len());
    for (chunk, paths) in items.chunks(256).zip(resolved.chunks(256)) {
        wait.check("git check-ignore")?;
        for (item, path) in chunk.iter().zip(paths) {
            if path.as_ref().is_none_or(|path| !ignored.contains(path)) {
                filtered.push(item.clone());
            }
        }
    }
    Ok(filtered)
}

/// The dispatch entry: validate then run, producing the tool-result text legacy
/// would put in `content`. Rejections come back as an `Err`, which is how the
/// executor marks `is_error`.
pub fn execute(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    context: &CallContext<'_>,
) -> Result<String> {
    execute_with_wait(
        pool,
        input,
        context,
        RpcWait::new(Some(LSP_CALL_TIMEOUT), &|| false),
    )
}

fn execute_with_wait(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    context: &CallContext<'_>,
    wait: RpcWait<'_>,
) -> Result<String> {
    wait.check("pool")?;
    let validation = validate_input(input, |path| (context.expand)(path), |path| file_kind(path));
    if let Validation::Reject { message, .. } = validation {
        bail!("{message}");
    }
    let output = call_with_wait(pool, input, context, wait)?;
    Ok(output.tool_result_content())
}

/// A [`CallContext`] backed by the real process: the workspace root as cwd,
/// `crate::attachments::expand_path` (the ported `expandPath`) for path
/// resolution, and `git check-ignore` shelled through the same bounded runner the
/// search tools use.
///
/// This exists so the executor's dispatch arm is one line and the production call
/// path is exercised by the same code the tests do, rather than the wiring being
/// deferred to a caller that would have to re-derive `expandPath`'s home/`~`/UNC
/// rules.
pub struct LspToolRuntime {
    cwd: PathBuf,
    is_windows: bool,
    expand: Box<dyn Fn(&str) -> PathBuf + Send + Sync>,
    check_ignore: Box<dyn Fn(&[String], &Path) -> Option<Vec<String>> + Send + Sync>,
}

impl LspToolRuntime {
    /// Bind to a workspace root and an explicit home.
    ///
    /// Home is a parameter rather than a `crate::config::home_dir()` read inside the
    /// constructor because `expandPath` resolves `~` through it: taking it as
    /// data keeps the tool's tests off the operator's real `~`, which the fleet
    /// hermeticity rule requires. The CLI passes the same home it already passes
    /// to the permission context.
    pub fn new(workspace_root: &Path, home: &Path) -> Self {
        let is_windows = cfg!(windows);
        let root = workspace_root.to_path_buf();
        let home_owned = home.to_path_buf();
        LspToolRuntime {
            cwd: root.clone(),
            is_windows,
            expand: Box::new(move |path: &str| {
                crate::attachments::expand_path(path, &root, &home_owned, is_windows)
            }),
            check_ignore: Box::new(git_check_ignore),
        }
    }

    /// The borrowed view the tool functions take.
    pub fn context(&self) -> CallContext<'_> {
        CallContext {
            cwd: &self.cwd,
            is_windows: self.is_windows,
            expand: self.expand.as_ref(),
            check_ignore: self.check_ignore.as_ref(),
        }
    }
}

/// `execFileNoThrowWithCwd('git', ['check-ignore', …paths])`
/// (`LSPTool.ts:583-592`): exit 0 lists the ignored paths on stdout, anything
/// else (1 = none ignored, 128 = not a repo, git missing) yields `None`, and the
/// timeout is 5 s.
pub fn git_check_ignore(paths: &[String], cwd: &Path) -> Option<Vec<String>> {
    git_check_ignore_with_wait(paths, cwd, RpcWait::new(None, &|| false))
}

fn git_check_ignore_with_wait(
    paths: &[String],
    cwd: &Path,
    wait: RpcWait<'_>,
) -> Option<Vec<String>> {
    wait.check("git check-ignore").ok()?;
    let mut command = std::process::Command::new("git");
    command.arg("check-ignore").args(paths).current_dir(cwd);
    let timeout = wait.remaining().min(Duration::from_secs(5));
    // run_bounded starts its timer after spawn. Keep the original deadline
    // active across process creation and stdout/stderr collection too.
    let interrupted = || (wait.cancelled)() || wait.remaining().is_zero();
    let output = super::shell_tools::run_bounded(command, &interrupted, timeout).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    Some(
        text.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

/// The dispatch arm's one call: build the process-backed runtime for this
/// workspace and run the tool.
///
/// Home is read here — the one place `expandPath`'s `~` rule touches the process —
/// so the executor's match arm stays a single line. A test that wants a pinned
/// home builds [`LspToolRuntime`] and calls [`execute`] directly instead.
pub fn execute_from_process(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    workspace_root: &Path,
) -> Result<String> {
    execute_process_with_wait(
        pool,
        input,
        workspace_root,
        RpcWait::new(Some(LSP_CALL_TIMEOUT), &|| false),
    )
}

fn execute_process_with_wait(
    pool: Option<&mut LspServerPool>,
    input: &Value,
    workspace_root: &Path,
    wait: RpcWait<'_>,
) -> Result<String> {
    let home = crate::config::home_dir().unwrap_or_default();
    let runtime = LspToolRuntime::new(workspace_root, &home);
    let context = CallContext {
        check_ignore: &|paths, cwd| git_check_ignore_with_wait(paths, cwd, wait),
        ..runtime.context()
    };
    execute_with_wait(pool, input, &context, wait)
}

pub(crate) fn execute_shared(
    shared: Option<&Mutex<LspServerPool>>,
    input: &Value,
    workspace_root: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    let wait = RpcWait::new(Some(LSP_CALL_TIMEOUT), cancelled);
    let mut pool = shared.map(|pool| wait.lock(pool, "pool")).transpose()?;
    execute_process_with_wait(pool.as_deref_mut(), input, workspace_root, wait)
}

pub(crate) fn shutdown_shared(shared: &Mutex<LspServerPool>, deadline: Duration) -> Result<()> {
    let wait = RpcWait::new(Some(deadline), &|| false);
    let mut pool = wait.lock(shared, "pool")?;
    pool.shutdown_with_deadline(Some(wait.remaining()))
}

#[cfg(test)]
mod exchange_tests {
    use super::*;

    #[test]
    fn cancellation_and_shutdown_bound_pool_lock_waits() {
        let pool = Mutex::new(LspServerPool::default());
        let _busy = pool.lock().unwrap();
        let checked = std::cell::Cell::new(false);
        let error = execute_shared(Some(&pool), &json!({}), Path::new("."), &|| {
            checked.replace(true)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "tool execution cancelled");
        assert!(shutdown_shared(&pool, Duration::from_millis(10)).is_err());
    }

    #[test]
    fn canonical_paths_share_the_plain_document_uri() {
        for (canonical, plain) in [
            (r"\\?\E:\a b\c.ts", r"E:\a b\c.ts"),
            (r"\\?\UNC\server\share\a.ts", r"\\server\share\a.ts"),
        ] {
            assert_eq!(
                path_to_file_url(canonical, true),
                path_to_file_url(plain, true)
            );
        }
    }

    #[test]
    fn cancelled_filter_stops_before_the_next_git_batch() {
        let items: Vec<_> = (0..101)
            .map(|i| json!({"uri": format!("file:///C:/repo/{i}.ts")}))
            .collect();
        let calls = std::cell::Cell::new(0);
        let context = CallContext {
            cwd: Path::new("."),
            is_windows: true,
            expand: &|path| PathBuf::from(path),
            check_ignore: &|batch, _| {
                calls.set(calls.get() + 1);
                assert_eq!(batch.len(), 50);
                assert_eq!(batch[0], "C:/repo/0.ts");
                None
            },
        };
        let cancelled = || calls.get() > 0;
        let wait = RpcWait::new(None, &cancelled);
        let error =
            filter_git_ignored_with_wait(&items, "findReferences", &context, wait).unwrap_err();
        assert_eq!(error.to_string(), "tool execution cancelled");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn rpc_reader_preserves_ordered_reader_results_and_errors() {
        let mut reader = FrameReader::new();
        let bodies = [
            r#"{"id":1,"result":[{"uri":"file:///x","line":0,"line":3}]}"#,
            r#"{"id":2,"result":null}"#,
            r#"{"id":5,"method":"workspace/configuration","params":{"items":["é","\uD83D\uDE00"]}}"#,
            "{\"id\":3,\"result\":\"a\nb\"}",
            r#"{"id":4,"result":1e999}"#,
        ];
        for body in bodies {
            reader.push(&encode_frame(body));
        }
        reader.push(&encode_frame("{"));
        for body in bodies {
            assert_eq!(
                reader.next_message(parse_rpc_message).unwrap(),
                Some(to_value(&Json::parse(body).unwrap()))
            );
        }
        assert_eq!(
            reader
                .next_message(parse_rpc_message)
                .unwrap_err()
                .to_string(),
            "LSP message is not valid JSON"
        );
    }

    fn scripted_pool(root: &Path, script: &str) -> LspServerPool {
        let prelude = r#"
import json, os, sys, time
def read():
    line = sys.stdin.buffer.readline()
    if not line:
        sys.exit(0)
    size = int(line.split(b':')[1])
    assert sys.stdin.buffer.readline() == b'\r\n'
    return json.loads(sys.stdin.buffer.read(size))
def send(**frame):
    data = json.dumps(dict(jsonrpc='2.0', **frame)).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(data) + data)
    sys.stdout.buffer.flush()
opened = 0
"#;
        let config = LspServerConfig {
            command: "python".into(),
            args: Some(vec!["-c".into(), [prelude, script].concat()]),
            extension_to_language: HashMap::from([(".ts".into(), "typescript".into())]),
            startup_timeout: Some(5000),
            ..Default::default()
        };
        let (pool, failures) = LspServerPool::new(&[("test".into(), config)], root, None);
        assert!(failures.is_empty());
        pool
    }

    #[test]
    fn timed_out_exchange_reopens_but_expired_backoff_reuses_the_connection() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file.ts"), "example").unwrap();
        let script = r#"
requests = 0
while True:
    frame = read()
    method = frame['method']
    if method == 'initialize':
        send(id=frame['id'], result={'capabilities': {}})
    elif method == 'textDocument/didOpen':
        opened += 1
    elif method == 'textDocument/hover':
        requests += 1
        if not os.path.exists('blocked'):
            open('blocked', 'x').close()
            sys.stdout.buffer.write(b'Content-Length: 40\r\n\r\n{')
            sys.stdout.buffer.flush()
            sys.stdin.buffer.read()
            break
        elif requests == 2:
            send(id=frame['id'], error={'code': -32801, 'message': 'content modified'})
        else:
            send(id=frame['id'], result={'contents': 'opened %d request %d' % (opened, requests)})
    elif method == 'shutdown':
        send(id=frame['id'], result=None)
    elif method == 'exit':
        break
"#;
        let mut pool = scripted_pool(root.path(), script);
        // Start the interpreter outside the short RPC budgets.
        pool.open_file("file.ts", "example").unwrap();
        pool.servers[0].retry_delay = Some(Duration::from_secs(5));
        let input = json!({"operation":"hover", "filePath":"file.ts", "line":1, "character":1});
        let runtime = LspToolRuntime::new(root.path(), root.path());
        let invoke = |pool: &mut LspServerPool, timeout| {
            let wait = RpcWait::new(Some(timeout), &|| false);
            execute_with_wait(Some(pool), &input, &runtime.context(), wait).unwrap()
        };
        let short = Duration::from_millis(350);
        let normal = Duration::from_secs(5);
        assert!(invoke(&mut pool, short).contains("did not reply in time"));
        assert_eq!(pool.state_of("test"), Some(ServerState::Stopped));
        assert!(!pool.is_file_open("file.ts"));
        assert_eq!(invoke(&mut pool, normal), "opened 1 request 1");
        assert!(invoke(&mut pool, short).contains("did not reply in time"));
        assert!(pool.is_file_open("file.ts"));
        assert_eq!(invoke(&mut pool, normal), "opened 1 request 3");
        pool.shutdown_with_deadline(Some(normal)).unwrap();
    }

    #[test]
    fn restart_reopens_document_and_reverse_ids_are_directional() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file.ts"), "example").unwrap();
        let script = r#"
while True:
    frame = read()
    method = frame['method']
    if method == 'textDocument/didOpen':
        opened += 1
    elif method in ('initialize', 'textDocument/hover'):
        key = frame['id']
        reverse = key if method == 'initialize' else str(key)
        send(id=reverse, method='workspace/configuration', params={'items': [{}]})
        answer = read()
        assert answer['id'] == reverse and answer['result'] == [None]
        if method == 'initialize':
            send(id=key, result={'capabilities': {}})
        elif not os.path.exists('first'):
            open('first', 'x').close()
            sys.stdout.buffer.write(b'Content-Length: 40\r\n\r\n{')
            sys.exit(0)
        else:
            send(id=str(key), result={'contents': 'wrong id type'})
            send(id=key, result={'contents': 'opened %d' % opened})
    elif method == 'shutdown':
        for _ in range(50):
            send(method='window/logMessage', params={})
            time.sleep(.02)
        send(id=frame['id'], result=None)
    elif method == 'exit':
        sys.exit(0)
"#;
        let mut pool = scripted_pool(root.path(), script);
        let input = json!({"operation":"hover", "filePath":"file.ts", "line":1, "character":1});
        let runtime = LspToolRuntime::new(root.path(), root.path());
        let invoke =
            |pool: &mut LspServerPool| execute(Some(pool), &input, &runtime.context()).unwrap();
        assert!(invoke(&mut pool).contains("connection closed"));
        assert!(!pool.is_file_open("file.ts"));
        assert_eq!(invoke(&mut pool), "opened 1");
        assert_eq!(invoke(&mut pool), "opened 1");
        let error = pool
            .shutdown_with_deadline(Some(Duration::from_millis(200)))
            .unwrap_err();
        assert!(error.to_string().contains("did not reply in time"));
    }
}
