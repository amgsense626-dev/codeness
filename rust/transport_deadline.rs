use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockingResponseDeadline {
    Aggregate(Duration),
    StreamingIdle,
}

/// Apply a request-level total deadline only to responses aggregated by the caller.
pub(crate) fn send_with_response_deadline(
    request: reqwest::blocking::RequestBuilder,
    deadline: BlockingResponseDeadline,
) -> Result<reqwest::blocking::Response, reqwest::Error> {
    match deadline {
        BlockingResponseDeadline::Aggregate(timeout) => request.timeout(timeout).send(),
        BlockingResponseDeadline::StreamingIdle => request.send(),
    }
}

/// Provider streams use the client's per-read deadline, while aggregate
/// requests also carry a total deadline through response body completion.
pub(crate) async fn send_with_response_deadline_async(
    request: reqwest::RequestBuilder,
    deadline: BlockingResponseDeadline,
) -> reqwest::Result<reqwest::Response> {
    match deadline {
        BlockingResponseDeadline::Aggregate(timeout) => request.timeout(timeout).send().await,
        BlockingResponseDeadline::StreamingIdle => request.send().await,
    }
}
