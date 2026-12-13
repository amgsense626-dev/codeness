//! Bounded token-count requests using the caller's configured HTTP transport.
//!
//! This small leaf is shared with the standalone regression harness. It never
//! constructs a client or reads environment variables: the inference client
//! supplies each request, its captured timeout and existing retry classification.

use std::{io::Read, time::Duration};

use anyhow::Result;
use reqwest::blocking::{RequestBuilder, Response};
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
        // In reqwest 0.12.28 the blocking client's timeout restarts per read.
        // A request timeout also installs one async total timer, carried into
        // the body, so it wakes an in-flight read at the original deadline.
        // Apply the captured budget before EACH send; retries get a new budget.
        let response = match request().ok()?.timeout(timeout).send() {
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
        return read_count(response);
    }
    None
}

fn read_count(response: Response) -> Option<usize> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return None;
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
