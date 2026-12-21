use super::*;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Instant,
};

use reqwest::{StatusCode, blocking::Client, redirect::Policy};
use serde_json::json;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

// All sockets bind to loopback, all clients bypass host proxies, and no real
// credentials or model endpoints are used. Server threads have bounded waits.
struct Server {
    url: String,
    requests: mpsc::Receiver<String>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(replies: Vec<Option<Vec<u8>>>) -> Self {
        Self::with_reply_delay(replies, Duration::ZERO)
    }

    fn with_reply_delay(replies: Vec<Option<Vec<u8>>>, reply_delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let url = format!(
            "http://{}/count_tokens?beta=true",
            listener.local_addr().unwrap()
        );
        let (sender, requests) = mpsc::channel();
        let worker = thread::spawn(move || {
            for reply in replies {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "expected request did not arrive");
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept: {error}"),
                    }
                };
                // Windows may inherit the listener's nonblocking mode on an
                // accepted socket; only accept polling should be nonblocking.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request = read_request(&mut stream);
                sender.send(request).expect("capture request");
                // None deliberately closes the connection before any response.
                if let Some(reply) = reply {
                    thread::sleep(reply_delay);
                    // Oversize/header-only tests may close before we finish.
                    let _ = stream.write_all(&reply);
                }
            }
        });
        Self {
            url,
            requests,
            worker: Some(worker),
        }
    }

    fn request(&self) -> String {
        self.requests
            .recv_timeout(Duration::from_secs(6))
            .expect("captured request")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("loopback server");
            }
        }
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let size = stream.read(&mut buffer).expect("read request");
        assert!(size > 0, "request ended before headers/body");
        bytes.extend_from_slice(&buffer[..size]);
        assert!(bytes.len() <= 64 * 1024, "test request too large");
        if let Some(header_end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= header_end + 4 + length {
                return String::from_utf8(bytes).expect("UTF-8 request");
            }
        }
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap()
}

fn reply(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn count_reply() -> Vec<u8> {
    reply("200 OK", br#"{"input_tokens":17}"#)
}

fn no_retry(_: RetryEvent<'_>, _: usize) -> Option<Duration> {
    None
}

#[test]
fn small_reply_uses_the_supplied_client_and_request() {
    let server = Server::new(vec![Some(count_reply())]);
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(2))
        .user_agent("synthetic-count-client")
        .build()
        .unwrap();
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || Ok(client
                .post(&server.url)
                .header("authorization", "Bearer synthetic-test-token")
                .header("anthropic-beta", "synthetic-beta")
                .header("x-session-test", "synthetic-session")
                .body(r#"{"model":"synthetic-model"}"#)),
            no_retry
        ),
        Some(17)
    );
    let request = server.request();
    let headers = request.to_ascii_lowercase();
    for expected in [
        "post /count_tokens?beta=true http/1.1",
        "user-agent: synthetic-count-client",
        "authorization: bearer synthetic-test-token",
        "anthropic-beta: synthetic-beta",
        "x-session-test: synthetic-session",
    ] {
        assert!(headers.contains(expected), "missing {expected}");
    }
    assert!(request.ends_with(r#"{"model":"synthetic-model"}"#));
}

#[test]
fn exact_limit_is_accepted() {
    let mut body = br#"{"input_tokens":17}"#.to_vec();
    body.resize(MAX_RESPONSE_BYTES, b' ');
    let server = Server::new(vec![Some(reply("200 OK", &body))]);
    let client = client();
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(&server.url)), no_retry),
        Some(17)
    );
}

#[test]
fn declared_oversize_is_rejected_without_waiting_for_body() {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_RESPONSE_BYTES + 1
    );
    let server = Server::new(vec![Some(response.into_bytes())]);
    let client = client();
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(&server.url)), no_retry),
        None
    );
}

#[test]
fn oversized_chunked_response_is_rejected_even_when_json_is_valid() {
    let mut body = br#"{"input_tokens":17}"#.to_vec();
    body.resize(MAX_RESPONSE_BYTES + 1, b' ');
    let mut response =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    // Spread the reply over chunks: neither per-chunk length nor a missing
    // Content-Length may bypass the cumulative response limit.
    for chunk in body.chunks(32768) {
        response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        response.extend_from_slice(chunk);
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"0\r\n\r\n");
    let server = Server::new(vec![Some(response)]);
    let client = client();
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || Ok(client.post(&server.url)),
            |_, _| panic!("must not retry body errors")
        ),
        None
    );
}

#[test]
fn oversized_eof_delimited_response_is_rejected() {
    let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
    response.extend_from_slice(br#"{"input_tokens":17}"#);
    response.resize(response.len() + MAX_RESPONSE_BYTES, b' ');
    let server = Server::new(vec![Some(response)]);
    let client = client();
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(&server.url)), no_retry),
        None
    );
}

#[test]
fn small_chunked_reply_is_accepted() {
    let body = br#"{"input_tokens":17}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        body.len(),
        String::from_utf8_lossy(body)
    );
    let server = Server::new(vec![Some(response.into_bytes())]);
    let client = client();
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(&server.url)), no_retry),
        Some(17)
    );
}

#[test]
fn truncated_reply_is_unavailable_and_not_retried() {
    let server = Server::new(vec![Some(
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}".to_vec(),
    )]);
    let client = client();
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || Ok(client.post(&server.url)),
            |_, _| panic!("must not replay truncated body")
        ),
        None
    );
}

#[test]
fn invalid_json_is_not_a_zero_count() {
    let server = Server::new(vec![Some(reply("200 OK", b"not json"))]);
    let client = client();
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(&server.url)), no_retry),
        None
    );
}

#[test]
fn metadata_requires_valid_utf8_without_changing_the_count() {
    let client = client();
    // Metadata does not change the count, and valid two-, three-, and four-byte
    // Unicode (including an actual replacement character) must stay accepted.
    for metadata in ["ASCII", "é", "中", "🦀", "\u{fffd}"] {
        let body = format!(r#"{{"input_tokens":0,"meta":"{metadata}"}}"#);
        let server = Server::new(vec![Some(reply("200 OK", body.as_bytes()))]);
        assert_eq!(
            send(
                REQUEST_TIMEOUT,
                || Ok(client.post(&server.url)),
                |_, _| panic!("must not retry body errors")
            ),
            Some(0),
            "valid metadata: {metadata:?}"
        );
    }
    // Replacing metadata with any isolated high byte makes the raw JSON invalid;
    // lossy decoding must not turn it into an accepted replacement character.
    for byte in 0x80_u8..=0xff {
        let mut body = br#"{"input_tokens":0,"meta":""#.to_vec();
        body.push(byte);
        body.extend_from_slice(br#""}"#);
        let server = Server::new(vec![Some(reply("200 OK", &body))]);
        assert_eq!(
            send(
                REQUEST_TIMEOUT,
                || Ok(client.post(&server.url)),
                |_, _| panic!("must not retry body errors")
            ),
            None,
            "isolated metadata byte: {byte:#04x}"
        );
    }
}

#[test]
fn redirect_is_not_followed() {
    // Keep a separate target listening: if the client follows the redirect,
    // accepting a connection below detects it even if no reply was returned.
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let response = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        target.local_addr().unwrap()
    );
    let server = Server::new(vec![Some(response.into_bytes())]);
    let client = client();
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || Ok(client.post(&server.url).body("synthetic-payload")),
            no_retry
        ),
        None
    );
    assert!(
        server
            .request()
            .starts_with("POST /count_tokens?beta=true ")
    );
    assert!(
        matches!(target.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[test]
fn retry_uses_policy_delay_and_rebuilds_the_request() {
    let server = Server::new(vec![
        Some(reply("429 Too Many Requests", b"")),
        Some(count_reply()),
    ]);
    let client = client();
    let mut builds = 0;
    let mut waits = Vec::new();
    let result = send_with_wait(
        REQUEST_TIMEOUT,
        || {
            builds += 1;
            Ok(client.post(&server.url).body(format!("attempt-{builds}")))
        },
        |event, attempt| {
            assert_eq!(attempt, 0);
            let RetryEvent::Response(response) = event else {
                panic!("expected status event")
            };
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            Some(Duration::from_millis(123))
        },
        |delay| waits.push(delay),
    );
    assert_eq!(result, Some(17));
    assert_eq!(builds, 2);
    assert_eq!(waits, [Duration::from_millis(123)]);
    assert!(server.request().ends_with("attempt-1"));
    assert!(server.request().ends_with("attempt-2"));
}

#[test]
fn retry_budget_cannot_be_extended_by_policy() {
    let server = Server::new(vec![
        Some(reply("503 Unavailable", b"")),
        Some(reply("503 Unavailable", b"")),
    ]);
    let client = client();
    let mut decisions = 0;
    let mut builds = 0;
    assert_eq!(
        send_with_wait(
            REQUEST_TIMEOUT,
            || {
                builds += 1;
                Ok(client.post(&server.url))
            },
            |_, _| {
                decisions += 1;
                Some(Duration::ZERO)
            },
            |_| {}
        ),
        None
    );
    assert_eq!(builds, 2);
    assert_eq!(decisions, 1);
}

#[test]
fn rejected_status_is_not_retried_when_policy_refuses() {
    let server = Server::new(vec![Some(reply("401 Unauthorized", b""))]);
    let client = client();
    let mut builds = 0;
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || {
                builds += 1;
                Ok(client.post(&server.url))
            },
            no_retry
        ),
        None
    );
    assert_eq!(builds, 1);
}

#[test]
fn transport_failure_can_be_retried_once() {
    let server = Server::new(vec![None, Some(count_reply())]);
    let client = client();
    let mut decisions = 0;
    assert_eq!(
        send_with_wait(
            REQUEST_TIMEOUT,
            || Ok(client.post(&server.url)),
            |event, attempt| {
                let RetryEvent::Transport(error) = event else {
                    panic!("expected transport error")
                };
                assert!(error.is_request() || error.is_connect() || error.is_timeout());
                assert_eq!(attempt, 0);
                decisions += 1;
                Some(Duration::ZERO)
            },
            |_| {}
        ),
        Some(17)
    );
    assert_eq!(decisions, 1);
}

#[test]
fn request_build_failure_does_not_send() {
    let mut builds = 0;
    assert_eq!(
        send(
            REQUEST_TIMEOUT,
            || {
                builds += 1;
                anyhow::bail!("synthetic builder failure")
            },
            |_, _| panic!("must not retry build errors")
        ),
        None
    );
    assert_eq!(builds, 1);
}

#[test]
fn preserves_numeric_count_semantics() {
    for (body, expected) in [
        (json!({"input_tokens": 0}), Some(0)),
        (json!({"input_tokens": 42}), Some(42)),
        (json!({"input_tokens": 1.1}), Some(2)),
        (json!({"input_tokens": -2}), Some(0)),
        (json!({"input_tokens": u64::MAX}), Some(usize::MAX)),
        (json!({"input_tokens": "42"}), None),
        (json!({"input_tokens": null}), None),
        (json!({"input_tokens": true}), None),
        (json!({}), None),
        (json!([]), None),
    ] {
        assert_eq!(input_tokens(&body), expected, "{body}");
    }
}

#[test]
fn uses_the_supplied_explicit_proxy() {
    let proxy = Server::new(vec![Some(count_reply())]);
    let client = Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::all(&proxy.url).unwrap())
        .redirect(Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    // This reserved name cannot be resolved as a real model service. The
    // configured local proxy must answer it, using an absolute request target.
    let endpoint = "http://synthetic-count.invalid/count_tokens?beta=true";
    assert_eq!(
        send(REQUEST_TIMEOUT, || Ok(client.post(endpoint)), no_retry),
        Some(17)
    );
    assert!(
        proxy
            .request()
            .starts_with(&format!("POST {endpoint} HTTP/1.1"))
    );
}

#[test]
fn uses_the_captured_request_timeout_instead_of_the_client_default() {
    let server = Server::with_reply_delay(vec![Some(count_reply())], Duration::from_millis(300));
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .unwrap();
    let mut timeout_seen = false;
    assert_eq!(
        send(
            Duration::from_millis(50),
            || Ok(client.post(&server.url)),
            |event, _| {
                let RetryEvent::Transport(error) = event else {
                    panic!("expected timeout")
                };
                assert!(error.is_timeout());
                timeout_seen = true;
                None
            }
        ),
        None
    );
    assert!(timeout_seen);
}

#[derive(Clone, Copy, Debug)]
enum Framing {
    Length,
    Chunked,
    Close,
}

const COUNT_BODY: &[u8] = br#"{"input_tokens":17}"#;

fn drip_headers(framing: Framing, length: usize) -> Vec<u8> {
    let mut headers = b"HTTP/1.1 200 OK\r\nConnection: close\r\n".to_vec();
    match framing {
        Framing::Length => {
            headers.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
        }
        Framing::Chunked => headers.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
        Framing::Close => {}
    }
    headers.extend_from_slice(b"\r\n");
    headers
}

fn write_drip(stream: &mut TcpStream, framing: Framing, bytes: &[u8]) -> std::io::Result<()> {
    if matches!(framing, Framing::Chunked) {
        write!(stream, "{:x}\r\n", bytes.len())?;
        stream.write_all(bytes)?;
        stream.write_all(b"\r\n")
    } else {
        stream.write_all(bytes)
    }
}

fn stopped(stop: &mpsc::Receiver<()>, delay: Duration) -> bool {
    !matches!(
        stop.recv_timeout(delay),
        Err(mpsc::RecvTimeoutError::Timeout)
    )
}

// The fixture NEVER sets RequestBuilder::timeout. Exercise the production send
// function that applies the same explicit timeout argument as the ApiClient.
fn send_streamed(
    budget: Duration,
    serve: impl FnOnce(&mut TcpStream, mpsc::Receiver<()>) -> usize + Send,
) -> (Option<usize>, Duration, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/count_tokens?beta=true",
        listener.local_addr().unwrap()
    );
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        // Only a per-blocking-wait budget; the total timer belongs to send().
        .timeout(budget)
        .build()
        .unwrap();
    thread::scope(|scope| {
        let (stop_tx, stop_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "expected streaming request");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_nodelay(true).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            assert!(read_request(&mut stream).starts_with("POST /count_tokens?beta=true "));
            serve(&mut stream, stop_rx)
        });
        let mut builds = 0;
        let started = Instant::now();
        let result = send(
            budget,
            || {
                builds += 1;
                Ok(client.post(&endpoint).body("synthetic-count-payload"))
            },
            |_, _| panic!("must not retry a successful response's body timeout"),
        );
        let elapsed = started.elapsed();
        // Record the return time BEFORE stopping/joining the slow peer. During
        // unwinding stop_tx also drops before the scoped worker is joined.
        let _ = stop_tx.send(());
        let progress = worker.join().expect("streaming count server");
        assert_eq!(builds, 1);
        (result, elapsed, progress)
    })
}

#[test]
fn slow_drip_has_one_total_request_deadline_and_body_timeout_is_not_retried() {
    let budget = Duration::from_millis(500);
    let gap = Duration::from_millis(25);
    const DRIPS: usize = 80;
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        // Valid JSON plus 80 spaces is far below the size cap, but takes four
        // budgets to finish. Each progress gap is only 1/20 of the budget.
        let (result, elapsed, progress) = send_streamed(budget, move |stream, stop| {
            stream
                .write_all(&drip_headers(framing, COUNT_BODY.len() + DRIPS))
                .unwrap();
            write_drip(stream, framing, COUNT_BODY).unwrap();
            let mut progress = 0;
            for _ in 0..DRIPS {
                if stopped(&stop, gap) || write_drip(stream, framing, b" ").is_err() {
                    return progress;
                }
                progress += 1;
            }
            if matches!(framing, Framing::Chunked) {
                let _ = stream.write_all(b"0\r\n\r\n");
            }
            progress
        });
        assert_eq!(result, None, "{framing:?}");
        assert!(progress > 0 && progress < DRIPS, "{framing:?}: {progress}");
        // The early failure before EOF is primary; this broad allowance avoids
        // asserting millisecond-precision scheduling on Windows runners.
        assert!(elapsed < Duration::from_secs(3), "{framing:?}: {elapsed:?}");
    }
}

#[test]
fn deadline_interrupts_a_read_started_at_eighty_percent_of_the_budget() {
    let budget = Duration::from_secs(1);
    let (result, elapsed, late_drip) = send_streamed(budget, |stream, stop| {
        stream.write_all(&drip_headers(Framing::Close, 0)).unwrap();
        stream.write_all(COUNT_BODY).unwrap();
        if stopped(&stop, Duration::from_millis(800)) || stream.write_all(b" ").is_err() {
            return 0;
        }
        // Keep the socket open. An after-read clock check cannot interrupt the
        // next blocked read and would return at about 1.8 s, not at 1 s.
        stopped(&stop, Duration::from_secs(4));
        1
    });
    assert_eq!(result, None);
    assert_eq!(late_drip, 1, "fixture did not reach the near-deadline read");
    assert!(elapsed < budget + Duration::from_millis(500), "{elapsed:?}");
}

#[test]
fn header_wait_and_body_share_the_total_request_budget() {
    let (result, _, completion) = send_streamed(Duration::from_secs(1), |stream, stop| {
        if stopped(&stop, Duration::from_millis(600)) {
            return 0;
        }
        stream.write_all(&drip_headers(Framing::Close, 0)).unwrap();
        stream.write_all(COUNT_BODY).unwrap();
        // EOF after 1.4 s fits a fresh body-only second, not the request budget.
        if stopped(&stop, Duration::from_millis(800)) {
            1
        } else {
            2
        }
    });
    assert_eq!(result, None);
    assert_eq!(completion, 1, "expected headers, then timeout before EOF");
}

#[test]
fn short_drip_within_the_total_budget_is_accepted() {
    let (result, _, progress) = send_streamed(Duration::from_secs(1), |stream, stop| {
        stream
            .write_all(&drip_headers(Framing::Chunked, 0))
            .unwrap();
        write_drip(stream, Framing::Chunked, COUNT_BODY).unwrap();
        for _ in 0..3 {
            if stopped(&stop, Duration::from_millis(25)) {
                return 0;
            }
            write_drip(stream, Framing::Chunked, b" ").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        3
    });
    assert_eq!(result, Some(17));
    assert_eq!(progress, 3);
}

#[test]
fn status_retry_gets_its_own_total_request_budget() {
    let server = Server::with_reply_delay(
        vec![Some(reply("503 Unavailable", b"")), Some(count_reply())],
        Duration::from_millis(600),
    );
    let client = client();
    let mut builds = 0;
    let mut decisions = 0;
    assert_eq!(
        send(
            Duration::from_secs(1),
            || {
                builds += 1;
                Ok(client.post(&server.url))
            },
            |event, attempt| {
                let RetryEvent::Response(response) = event else {
                    panic!("expected retryable status")
                };
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(attempt, 0);
                decisions += 1;
                Some(Duration::ZERO)
            },
        ),
        Some(17)
    );
    assert_eq!((builds, decisions), (2, 1));
}
