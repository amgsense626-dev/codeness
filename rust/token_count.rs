//! Bounded token-count requests using the caller's configured HTTP transport.
//!
//! This small leaf is shared with the standalone regression harness. It never
//! constructs a client or reads environment variables: the inference client
//! supplies each request, its captured timeout and existing retry classification.

use std::time::Duration;

use anyhow::Result;
use reqwest::{RequestBuilder, Response};
use serde_json::Value;

// A count reply is a tiny JSON object, not a model completion. Limit both
// declared and streamed bodies, including peers that omit Content-Length.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
// Counting has its own one-retry budget, independent of an inference turn.
pub(super) const MAX_RETRIES: usize = 1;

pub(super) enum RetryEvent<'a> {
    Transport(&'a reqwest::Error),
    Response(&'a Response),
}

/// Give each attempt one connect-through-body budget, including any blocked read.
pub(super) fn send(
    timeout: Duration,
    request: impl FnMut() -> Result<RequestBuilder>,
    retry_delay: impl FnMut(RetryEvent<'_>, usize) -> Option<Duration>,
) -> Option<usize> {
    send_with_wait(timeout, request, retry_delay, std::thread::sleep)
}

fn send_with_wait(
    timeout: Duration,
    mut request: impl FnMut() -> Result<RequestBuilder>,
    mut retry_delay: impl FnMut(RetryEvent<'_>, usize) -> Option<Duration>,
    mut wait: impl FnMut(Duration),
) -> Option<usize> {
    for attempt in 0..=MAX_RETRIES {
        // A request-level timeout carries one budget through the body. Rebuild it
        // on every attempt so the retry has a fresh deadline.
        let request = request().ok()?.timeout(timeout);
        let response = match crate::runtime::block_on_io(async { request.send().await }) {
            Ok(response) => response,
            Err(error) => {
                if attempt == MAX_RETRIES {
                    return None;
                }
                let delay = retry_delay(RetryEvent::Transport(&error), attempt)?;
                wait(delay);
                continue;
            }
        };
        if !response.status().is_success() {
            if attempt == MAX_RETRIES {
                return None;
            }
            let delay = retry_delay(RetryEvent::Response(&response), attempt)?;
            // Release this socket before backoff and the next attempt.
            drop(response);
            wait(delay);
            continue;
        }
        // Body/protocol errors are not replayed, matching the counting API's
        // existing failure semantics. In particular, an oversize reply is not
        // an invitation to download the same payload a second time.
        return crate::runtime::block_on_io(read_count(response));
    }
    None
}

async fn read_count(mut response: Response) -> Option<usize> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice::<Value>(&bytes).ok()?;
    input_tokens(&body)
}

/// Preserve the legacy number guard: non-numbers are unavailable, negative
/// values saturate to zero and fractional positive counts round upward.
fn input_tokens(body: &Value) -> Option<usize> {
    let number = body.get("input_tokens")?;
    if !number.is_number() {
        return None;
    }
    if let Some(count) = number.as_u64() {
        return Some(usize::try_from(count).unwrap_or(usize::MAX));
    }
    let float = number.as_f64()?;
    if !float.is_finite() {
        return None;
    }
    if float <= 0.0 {
        return Some(0);
    }
    Some(float.ceil() as usize)
}

#[cfg(test)]
#[path = "../tests/token_count_regressions.rs"]
mod tests;
