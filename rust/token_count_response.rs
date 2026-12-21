//! Bounded JSON reads for the published async token-count transport.
//!
//! Sending stays separate from reading so the caller retains its existing
//! transport/status retry decisions. Body failures are final at that call site.

use std::time::Duration;

use reqwest::{RequestBuilder, Response};
use serde_json::Value;

// A count reply is metadata, not a completion. Include all fields and trailing
// whitespace in this one-MiB cumulative body allowance.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Send one attempt on the caller's async client with its captured total budget.
pub(super) async fn send(
    request: RequestBuilder,
    timeout: Duration,
) -> Result<Response, reqwest::Error> {
    // Async ClientBuilder::timeout already provides a total deadline. Explicit
    // request configuration makes the captured budget follow this attempt too;
    // the same timer continues through body reads, not a new per-chunk budget.
    request.timeout(timeout).send().await
}

/// Read a successful response completely, without accepting a lossy JSON prefix.
pub(super) async fn read(mut response: Response) -> Option<Value> {
    // Leave non-success bodies unread, even if their declaration is oversized.
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        // Reject before copying, including chunked/EOF-delimited responses.
        // reqwest has already allocated this chunk: this bounds our cumulative
        // buffer, not the HTTP stack's individual frame/chunk allocation.
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    // Decode every field, including unknown metadata, strictly as UTF-8 JSON.
    // A read error after valid JSON still returns None instead of that prefix.
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
#[path = "../tests/token_count_response_regressions.rs"]
mod tests;
