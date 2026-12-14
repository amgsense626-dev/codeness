//! Bounded token-count requests using the caller's configured HTTP transport.
//!
//! This small leaf is shared with the standalone regression harness. It never
//! constructs a client or reads environment variables: the inference client
//! supplies each request, its captured timeout and existing retry classification.

use std::{
    io::Read,
    time::{Duration, Instant},
};

use anyhow::Result;
use reqwest::blocking::{RequestBuilder, Response};
use serde_json::Value;

// A count reply is a tiny JSON object, not a model completion. Limit both
// declared and streamed bodies, including peers that omit Content-Length.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
// Counting has its own one-retry budget, independent of an inference turn.
pub(super) const MAX_RETRIES: usize = 1;
// A server-directed wait must not turn this metadata request into a six-hour
// sleep. The caller's smaller captured timeout takes precedence.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(32);
const RETRY_WAIT_SLICE: Duration = Duration::from_millis(50);

pub(super) enum RetryEvent<'a> {
    Transport(&'a reqwest::Error),
    Response(&'a Response),
}

/// Give each attempt one connect-through-body budget, including any blocked read.
/// One additional deadline bounds the whole retry wait; expiring it returns `None`.
pub(super) fn send(
    timeout: Duration,
    request: impl FnMut() -> Result<RequestBuilder>,
    retry_delay: impl FnMut(RetryEvent<'_>, usize) -> Option<Duration>,
) -> Option<usize> {
    let retry_deadline = retry_wait_deadline(timeout);
    send_with_wait(timeout, request, retry_delay, move |delay| {
        wait_for_retry(delay, retry_deadline)
    })
}

fn send_with_wait(
    timeout: Duration,
    mut request: impl FnMut() -> Result<RequestBuilder>,
    mut retry_delay: impl FnMut(RetryEvent<'_>, usize) -> Option<Duration>,
    mut wait: impl FnMut(Duration) -> bool,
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
                if !wait(delay) {
                    return None;
                }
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
            if !wait(delay) {
                return None;
            }
            continue;
        }
        // Body/protocol errors are not replayed, matching the counting API's
        // existing failure semantics. In particular, an oversize reply is not
        // an invitation to download the same payload a second time.
        return read_count(response);
    }
    None
}

fn retry_wait_budget(timeout: Duration) -> Duration {
    timeout.min(MAX_RETRY_WAIT)
}

fn retry_wait_deadline(timeout: Duration) -> Instant {
    Instant::now() + retry_wait_budget(timeout)
}

fn wait_for_retry(delay: Duration, deadline: Instant) -> bool {
    let started = Instant::now();
    loop {
        let elapsed = started.elapsed();
        if elapsed >= delay {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let remaining_delay = delay.saturating_sub(elapsed);
        let remaining_budget = deadline.saturating_duration_since(now);
        std::thread::sleep(remaining_delay.min(remaining_budget).min(RETRY_WAIT_SLICE));
    }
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
