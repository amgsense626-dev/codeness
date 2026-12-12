//! Bounded bootstrap JSON reads and the existing one-refresh OAuth retry rule.
//!
//! Kept as a production leaf so the development harness exercises the actual
//! reader/status handling and retry policy without compiling the startup stack.

use std::{io::Read, time::Duration};

use reqwest::blocking::{RequestBuilder, Response};
use serde_json::Value;

// Bootstrap contains client-cache metadata and model descriptions, not model
// output. Four MiB leaves generous room for growing metadata while bounding
// the raw body (including whitespace), even without a usable Content-Length.
const MAX_BOOTSTRAP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ResponseError {
    Unauthorized,
    RequestFailed(String),
}

/// Send one attempt with a single network deadline, including the entire body.
pub(super) fn send_response(
    request: RequestBuilder,
    timeout: Duration,
) -> Result<Value, ResponseError> {
    // In locked reqwest 0.12.28, blocking ClientBuilder::timeout only bounds
    // each blocking wait, so Response::read restarts that budget on every read.
    // RequestBuilder::timeout additionally reaches the internal async request:
    // its one total-timeout Sleep is carried into TotalTimeoutBody and wakes an
    // in-flight read at that same deadline, without waiting another full budget.
    // Set it BEFORE sending; Response has no public remaining-timeout setter.
    // No extra runtime, worker thread or dependency is needed for this bridge.
    let response = request
        .timeout(timeout)
        .send()
        .map_err(|error| ResponseError::RequestFailed(error.to_string()))?;
    read_response(response)
}

fn read_response(response: Response) -> Result<Value, ResponseError> {
    // Preserve status precedence: a 401 must refresh without reading its body,
    // and other failing statuses must keep their existing request-error text.
    let status = response.status().as_u16();
    if status == 401 {
        return Err(ResponseError::Unauthorized);
    }
    if !(200..300).contains(&status) {
        return Err(ResponseError::RequestFailed(format!(
            "Request failed with status code {status}"
        )));
    }
    let content_length = response.content_length();
    read_body(response, content_length).map_err(ResponseError::RequestFailed)
}

fn read_body(reader: impl Read, content_length: Option<u64>) -> Result<Value, String> {
    let too_large =
        || format!("bootstrap response exceeds {MAX_BOOTSTRAP_RESPONSE_BYTES} byte limit");
    if content_length.is_some_and(|length| length > MAX_BOOTSTRAP_RESPONSE_BYTES as u64) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    reader
        .take(MAX_BOOTSTRAP_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_BOOTSTRAP_RESPONSE_BYTES {
        return Err(too_large());
    }
    // Do not use lossy text decoding or accept only a valid JSON prefix. Invalid
    // UTF-8, trailing data and oversized trailing whitespace must all fail.
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

/// The same retry rule used by `fetch_bootstrap_with`: only the first 401, and
/// only when an OAuth token was present, may refresh and send once more. Body
/// read/size/JSON failures remain request failures, never retry invitations.
pub(super) fn with_oauth_401_retry<T, E>(
    mut token: Option<String>,
    mut send: impl FnMut(&Option<String>) -> Result<T, E>,
    mut refresh: impl FnMut() -> Option<String>,
    is_unauthorized: impl Fn(&E) -> bool,
) -> Result<T, E> {
    match send(&token) {
        Err(error) if is_unauthorized(&error) && token.is_some() => {
            token = refresh().or(token);
            send(&token)
        }
        result => result,
    }
}

#[cfg(test)]
#[path = "../tests/bootstrap_response_regressions.rs"]
mod tests;
