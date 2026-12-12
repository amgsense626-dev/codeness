//! Response policy for Claude.ai MCP connector metadata, not MCP tool payloads.
//!
//! Kept independent of auth/config/registry so the development harness can load
//! this exact production reader. The caller supplies the existing JSON schema.

use std::io::Read;
use std::time::Duration;

use serde::de::DeserializeOwned;

/// Legacy `FETCH_TIMEOUT_MS` (`claudeai.ts:30`), now also a total request deadline.
pub const FETCH_TIMEOUT_MS: u64 = 5_000;

/// Local resource policy, NOT a protocol maximum: discovery requests one page
/// of 1000 metadata rows (id, display name, URL). Four MiB leaves roughly 4 KiB
/// per requested row plus envelope headroom; larger documents fail closed.
/// This does not impose a row-count/string-length schema rule and does not
/// apply to the separate MCP tool/resource transport.
pub const MAX_MCP_METADATA_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Why a fetch produced no rows. Legacy collapses all of these into `{}`; the
/// distinction exists for the debug log and tests, never for callers deciding
/// what to do — every arm becomes the empty map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeAiMcpFetchError {
    /// Transport failure, including the 5-second timeout.
    Transport(String),
    /// Axios' default `validateStatus` rejects every non-2xx response.
    Status(u16),
    /// A 2xx body that is not the `{data: [...]}` envelope.
    Body(String),
}

impl std::fmt::Display for ClaudeAiMcpFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Status(status) => write!(formatter, "status {status}"),
            Self::Body(error) => write!(formatter, "invalid response: {error}"),
        }
    }
}

impl std::error::Error for ClaudeAiMcpFetchError {}

/// Send exactly once. RequestBuilder::timeout reaches reqwest's underlying
/// async total deadline, which survives every blocking Read used by Take.
/// ClientBuilder::timeout alone restarts its wait for each blocking read.
/// Five seconds now covers headers AND body together, intentionally stricter
/// than the previous separate five-second headers/body waits.
pub(super) fn fetch<T: DeserializeOwned>(
    request: reqwest::blocking::RequestBuilder,
) -> Result<T, ClaudeAiMcpFetchError> {
    let response = request
        .timeout(Duration::from_millis(FETCH_TIMEOUT_MS))
        .send()
        .map_err(|error| ClaudeAiMcpFetchError::Transport(classify_reqwest_error(&error)))?;
    read_metadata(
        response.status().as_u16(),
        response.content_length(),
        response,
    )
}

fn read_metadata<T: DeserializeOwned>(
    status: u16,
    declared_length: Option<u64>,
    body: impl Read,
) -> Result<T, ClaudeAiMcpFetchError> {
    // Error bodies are not consumed, even when oversized, truncated or stalled.
    if !(200..300).contains(&status) {
        return Err(ClaudeAiMcpFetchError::Status(status));
    }
    let limit = MAX_MCP_METADATA_BODY_BYTES;
    let too_large = || ClaudeAiMcpFetchError::Body(format!("response body exceeds {limit} bytes"));
    if declared_length.is_some_and(|length| length > limit as u64) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    body.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ClaudeAiMcpFetchError::Transport(error.to_string()))?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    // Parse the caller's schema directly: never repair invalid UTF-8, including
    // malformed bytes inside otherwise syntactically valid JSON string values.
    // Validate even ignored fields: a schema may skip their string contents.
    std::str::from_utf8(&bytes).map_err(|error| ClaudeAiMcpFetchError::Body(error.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|error| ClaudeAiMcpFetchError::Body(error.to_string()))
}

fn classify_reqwest_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "Claude.ai MCP request timeout".to_owned();
    }
    if error.is_connect() {
        return "Cannot connect to server".to_owned();
    }
    error.to_string()
}

#[cfg(test)]
#[path = "../tests/mcp_response_regressions.rs"]
mod tests;
