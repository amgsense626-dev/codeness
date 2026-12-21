use super::*;
use std::{
    io::{self, Cursor, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use reqwest::{blocking::Client, redirect::Policy};
use serde_json::json;

fn size_error() -> String {
    format!("bootstrap response exceeds {MAX_BOOTSTRAP_RESPONSE_BYTES} byte limit")
}

fn padded_body(size: usize) -> Vec<u8> {
    let mut bytes = br#"{"client_data":{"enabled":true},"additional_model_options":[]}"#.to_vec();
    assert!(size >= bytes.len());
    bytes.resize(size, b' ');
    bytes
}

fn body_result(reader: impl Read, length: Option<u64>) -> Result<Value, ResponseError> {
    read_body(reader, length).map_err(ResponseError::RequestFailed)
}

fn unauthorized(error: &ResponseError) -> bool {
    matches!(error, ResponseError::Unauthorized)
}

// Exercise the same retry driver as fetch_bootstrap_with, with OAuth present so
// a body error accidentally classified as Unauthorized would trigger refresh.
fn without_retry(
    mut send: impl FnMut() -> Result<Value, ResponseError>,
) -> Result<Value, ResponseError> {
    let mut sends = 0;
    let result = with_oauth_401_retry(
        Some("synthetic-old-token".to_owned()),
        |_| {
            sends += 1;
            send()
        },
        || panic!("must not refresh/retry a body or non-401 status error"),
        unauthorized,
    );
    assert_eq!(sends, 1);
    result
}

#[test]
fn below_and_exact_limit_are_accepted_with_or_without_content_length() {
    let expected = json!({"client_data": {"enabled": true}, "additional_model_options": []});
    for size in [
        MAX_BOOTSTRAP_RESPONSE_BYTES - 1,
        MAX_BOOTSTRAP_RESPONSE_BYTES,
    ] {
        let bytes = padded_body(size);
        for length in [None, Some(size as u64)] {
            assert_eq!(read_body(bytes.as_slice(), length).unwrap(), expected);
        }
    }
}

#[test]
fn exact_limit_can_be_json_content_instead_of_whitespace_padding() {
    let prefix = br#"{"client_data":{"padding":""#;
    let suffix = br#""}}"#;
    let mut bytes = prefix.to_vec();
    bytes.resize(MAX_BOOTSTRAP_RESPONSE_BYTES - suffix.len(), b'x');
    bytes.extend_from_slice(suffix);
    let value = read_body(bytes.as_slice(), Some(MAX_BOOTSTRAP_RESPONSE_BYTES as u64)).unwrap();
    assert_eq!(
        value["client_data"]["padding"].as_str().unwrap().len(),
        MAX_BOOTSTRAP_RESPONSE_BYTES - prefix.len() - suffix.len()
    );
}

#[test]
fn one_byte_over_is_rejected_even_with_an_understated_content_length() {
    let bytes = padded_body(MAX_BOOTSTRAP_RESPONSE_BYTES + 1);
    for length in [None, Some(0), Some(MAX_BOOTSTRAP_RESPONSE_BYTES as u64)] {
        assert_eq!(read_body(bytes.as_slice(), length), Err(size_error()));
    }
}

struct MustNotRead;

impl Read for MustNotRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("oversized Content-Length must be rejected before reading");
    }
}

#[test]
fn oversized_declared_lengths_are_rejected_without_touching_the_reader() {
    for length in [MAX_BOOTSTRAP_RESPONSE_BYTES as u64 + 1, u64::MAX] {
        assert_eq!(read_body(MustNotRead, Some(length)), Err(size_error()));
    }
}

struct EndlessWhitespace {
    read: usize,
}

impl Read for EndlessWhitespace {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // The stream starts with valid JSON and then has unbounded whitespace.
        // Parsing a prefix would accept it; unbounded read_to_end would hang.
        assert!(
            self.read + buffer.len() <= MAX_BOOTSTRAP_RESPONSE_BYTES + 1,
            "the bounded reader attempted to consume more than limit + 1"
        );
        buffer.fill(b' ');
        for (index, byte) in buffer.iter_mut().enumerate() {
            match self.read + index {
                0 => *byte = b'{',
                1 => *byte = b'}',
                _ => break,
            }
        }
        self.read += buffer.len();
        Ok(buffer.len())
    }
}

#[test]
fn reads_at_most_limit_plus_one_from_an_unbounded_valid_json_prefix() {
    let mut reader = EndlessWhitespace { read: 0 };
    assert_eq!(read_body(&mut reader, None), Err(size_error()));
    assert_eq!(reader.read, MAX_BOOTSTRAP_RESPONSE_BYTES + 1);
}

struct Fragmented<R>(R);

impl<R: Read> Read for Fragmented<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = buffer.len().min(997);
        self.0.read(&mut buffer[..length])
    }
}

#[test]
fn absent_length_is_bounded_cumulatively_across_small_reads() {
    for extra in [0, 1] {
        let bytes = padded_body(MAX_BOOTSTRAP_RESPONSE_BYTES + extra);
        let result = read_body(Fragmented(Cursor::new(bytes)), None);
        if extra == 0 {
            assert!(result.is_ok());
        } else {
            assert_eq!(result, Err(size_error()));
        }
    }
}

#[test]
fn json_must_be_complete_and_have_no_trailing_non_whitespace() {
    for bytes in [
        b"".as_slice(),
        b"not json",
        b"{",
        b"{}{}",
        b"{} trailing data",
        b"{}\0",
    ] {
        assert!(read_body(bytes, None).is_err(), "{bytes:?}");
    }
    assert_eq!(read_body(b" \r\n{}\t ".as_slice(), None), Ok(json!({})));
}

#[test]
fn isolated_non_utf8_bytes_in_metadata_are_rejected_without_lossy_replacement() {
    for byte in 0x80_u8..=0xff {
        let mut body = br#"{"client_data":{"label":""#.to_vec();
        body.push(byte);
        body.extend_from_slice(br#""}}"#);
        assert!(read_body(body.as_slice(), None).is_err(), "{byte:#04x}");
    }
    for label in ["ASCII", "é", "中文", "🦀", "\u{fffd}"] {
        let expected = json!({"client_data": {"label": label}});
        let bytes = serde_json::to_vec(&expected).unwrap();
        assert_eq!(read_body(bytes.as_slice(), None).unwrap(), expected);
    }
}

struct FailAfterJson(Cursor<&'static [u8]>);

impl Read for FailAfterJson {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.0.position() < self.0.get_ref().len() as u64 {
            self.0.read(buffer)
        } else {
            Err(io::Error::other("synthetic bootstrap read failure"))
        }
    }
}

#[test]
fn a_read_error_after_a_complete_json_prefix_is_not_accepted_or_retried() {
    let result = without_retry(|| body_result(FailAfterJson(Cursor::new(b"{}")), None));
    assert_eq!(
        result,
        Err(ResponseError::RequestFailed(
            "synthetic bootstrap read failure".to_owned()
        ))
    );
}

#[test]
fn size_and_json_errors_are_request_failures_and_are_not_retried() {
    let oversized = padded_body(MAX_BOOTSTRAP_RESPONSE_BYTES + 1);
    for (bytes, length) in [
        (oversized.as_slice(), None),
        (b"{}".as_slice(), Some(u64::MAX)),
        (b"{bad json}".as_slice(), None),
        (b"{\"client_data\":\"\xff\"}".as_slice(), None),
    ] {
        assert!(matches!(
            without_retry(|| body_result(bytes, length)),
            Err(ResponseError::RequestFailed(_))
        ));
    }
}

#[derive(Clone, Copy, Debug)]
enum Framing {
    Length,
    Chunked,
    Close,
}

fn reply(body: &[u8], framing: Framing) -> Vec<u8> {
    let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n".to_vec();
    match framing {
        Framing::Length => {
            response
                .extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
            response.extend_from_slice(body);
        }
        Framing::Chunked => {
            response.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
            for chunk in body.chunks(8191) {
                response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                response.extend_from_slice(chunk);
                response.extend_from_slice(b"\r\n");
            }
            response.extend_from_slice(b"0\r\n\r\n");
        }
        Framing::Close => {
            response.extend_from_slice(b"\r\n");
            response.extend_from_slice(body);
        }
    }
    response
}

// Only loopback sockets, no environment proxies, credentials or live endpoints.
// Accept and socket I/O are time-bounded, including when an assertion fails.
fn read_http(reply: Vec<u8>) -> Result<Value, ResponseError> {
    read_http_with(Duration::from_secs(5), move |stream, _stop| {
        // The bounded reader may close early when it rejects an oversized body.
        let _ = stream.write_all(&reply);
        0
    })
    .0
}

fn read_http_with(
    budget: Duration,
    serve: impl FnOnce(&mut TcpStream, mpsc::Receiver<()>) -> usize + Send + 'static,
) -> (Result<Value, ResponseError>, Duration, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/api/claude_cli/bootstrap",
        listener.local_addr().unwrap()
    );
    let (stop_tx, stop_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "bootstrap request did not arrive"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept bootstrap request: {error}"),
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
        let mut request = Vec::new();
        let mut buffer = [0_u8; 2048];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).expect("bootstrap request headers");
            assert!(read > 0);
            request.extend_from_slice(&buffer[..read]);
            assert!(request.len() <= 16 * 1024);
        }
        assert!(request.starts_with(b"GET /api/claude_cli/bootstrap HTTP/1.1\r\n"));
        serve(&mut stream, stop_rx)
    });
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        // This alone is only a per-blocking-wait limit. The request-level total
        // deadline is set by production send_response, never by the fixture.
        .timeout(budget)
        .build()
        .unwrap();
    let started = Instant::now();
    let result = send_response(client.get(endpoint), budget);
    let elapsed = started.elapsed();
    // Do not make successful deadline cancellation wait for the server's script
    // to finish. The fixture is joined, not detached, even for a slow peer.
    let _ = stop_tx.send(());
    let served = worker.join().expect("bootstrap loopback server");
    (result, elapsed, served)
}

fn stopped(stop: &mpsc::Receiver<()>, delay: Duration) -> bool {
    !matches!(
        stop.recv_timeout(delay),
        Err(mpsc::RecvTimeoutError::Timeout)
    )
}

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

fn write_drip(stream: &mut TcpStream, framing: Framing, bytes: &[u8]) -> io::Result<()> {
    if matches!(framing, Framing::Chunked) {
        write!(stream, "{:x}\r\n", bytes.len())?;
        stream.write_all(bytes)?;
        stream.write_all(b"\r\n")
    } else {
        stream.write_all(bytes)
    }
}

#[test]
fn real_http_slow_drip_has_one_total_deadline_and_is_not_retried() {
    // Each gap is far below the budget, but the valid JSON + whitespace stream
    // takes four budgets to finish. Per-read idle timeouts wrongly accept it.
    let budget = Duration::from_millis(500);
    let gap = Duration::from_millis(25);
    const DRIPS: usize = 80;
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        let mut observation = None;
        let result = without_retry(|| {
            let (result, elapsed, drips) = read_http_with(budget, move |stream, stop| {
                stream.write_all(&drip_headers(framing, 2 + DRIPS)).unwrap();
                write_drip(stream, framing, b"{}").unwrap();
                let mut drips = 0;
                for _ in 0..DRIPS {
                    if stopped(&stop, gap) || write_drip(stream, framing, b" ").is_err() {
                        return drips;
                    }
                    drips += 1;
                }
                if matches!(framing, Framing::Chunked) {
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
                drips
            });
            observation = Some((elapsed, drips));
            result
        });
        assert!(
            matches!(result, Err(ResponseError::RequestFailed(_))),
            "{framing:?}: {result:?}"
        );
        let (elapsed, drips) = observation.unwrap();
        assert!(
            drips > 0,
            "fixture did not deliver slow progress: {framing:?}"
        );
        assert!(drips < DRIPS, "deadline waited for EOF: {framing:?}");
        // Broad scheduler allowance, not a millisecond-precision clock claim.
        // The early error and unfinished stream are the primary assertions.
        assert!(elapsed < Duration::from_secs(3), "{framing:?}: {elapsed:?}");
    }
}

#[test]
fn real_http_deadline_interrupts_a_read_started_near_the_budget_end() {
    let budget = Duration::from_secs(1);
    let mut observation = None;
    let result = without_retry(|| {
        let (result, elapsed, late_drip) = read_http_with(budget, move |stream, stop| {
            stream.write_all(&drip_headers(Framing::Close, 0)).unwrap();
            stream.write_all(b"{}").unwrap();
            if stopped(&stop, Duration::from_millis(800)) {
                return 0;
            }
            if stream.write_all(b" ").is_err() {
                return 0;
            }
            // The next read must wake at the original deadline, not at 1.8 s.
            stopped(&stop, Duration::from_secs(4));
            1
        });
        observation = Some((elapsed, late_drip));
        result
    });
    assert!(
        matches!(result, Err(ResponseError::RequestFailed(_))),
        "{result:?}"
    );
    let (elapsed, late_drip) = observation.unwrap();
    assert_eq!(late_drip, 1, "fixture did not reach the near-deadline read");
    // 500 ms of scheduling slack still rejects the old extra full read budget.
    assert!(elapsed < budget + Duration::from_millis(500), "{elapsed:?}");
}

#[test]
fn real_http_header_wait_and_body_share_the_request_deadline() {
    let budget = Duration::from_secs(1);
    let mut completed = None;
    let result = without_retry(|| {
        let (result, _, finished) = read_http_with(budget, move |stream, stop| {
            if stopped(&stop, Duration::from_millis(600)) {
                return 0;
            }
            stream.write_all(&drip_headers(Framing::Close, 0)).unwrap();
            stream.write_all(b"{}").unwrap();
            // EOF at 1.4 s would be within a fresh one-second *body* budget.
            // It is not within the request's original one-second total budget.
            if stopped(&stop, Duration::from_millis(800)) {
                1
            } else {
                2
            }
        });
        completed = Some(finished);
        result
    });
    assert!(
        matches!(result, Err(ResponseError::RequestFailed(_))),
        "{result:?}"
    );
    assert_eq!(
        completed,
        Some(1),
        "expected headers, then timeout before EOF"
    );
}

#[test]
fn real_http_short_drip_within_the_total_budget_is_accepted() {
    let (result, _, drips) = read_http_with(Duration::from_secs(1), |stream, stop| {
        stream
            .write_all(&drip_headers(Framing::Chunked, 0))
            .unwrap();
        write_drip(stream, Framing::Chunked, b"{}").unwrap();
        for _ in 0..3 {
            if stopped(&stop, Duration::from_millis(25)) {
                return 0;
            }
            write_drip(stream, Framing::Chunked, b" ").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        3
    });
    assert_eq!(result, Ok(json!({})));
    assert_eq!(drips, 3);
}

#[test]
fn real_http_oauth_retry_starts_a_new_request_budget() {
    let budget = Duration::from_secs(1);
    let mut sends = 0;
    let mut refreshes = 0;
    let result = with_oauth_401_retry(
        Some("synthetic-old-token".to_owned()),
        |token| {
            sends += 1;
            let response = if sends == 1 {
                assert_eq!(token.as_deref(), Some("synthetic-old-token"));
                status_headers(401)
            } else {
                assert_eq!(token.as_deref(), Some("synthetic-new-token"));
                reply(b"{}", Framing::Length)
            };
            read_http_with(budget, move |stream, stop| {
                // Each attempt fits one second; together they exceed it. A
                // shared retry deadline would incorrectly reject the second.
                if !stopped(&stop, Duration::from_millis(600)) {
                    let _ = stream.write_all(&response);
                }
                0
            })
            .0
        },
        || {
            refreshes += 1;
            Some("synthetic-new-token".to_owned())
        },
        unauthorized,
    );
    assert_eq!(result, Ok(json!({})));
    assert_eq!((sends, refreshes), (2, 1));
}

#[test]
fn real_http_small_and_exact_limit_work_for_length_chunked_and_eof_framing() {
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        for bytes in [b"{}".to_vec(), padded_body(MAX_BOOTSTRAP_RESPONSE_BYTES)] {
            let expected: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                read_http(reply(&bytes, framing)).unwrap(),
                expected,
                "{framing:?}"
            );
        }
    }
}

#[test]
fn real_http_oversized_valid_json_plus_whitespace_is_not_retried() {
    let bytes = padded_body(MAX_BOOTSTRAP_RESPONSE_BYTES + 1);
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        assert_eq!(
            without_retry(|| read_http(reply(&bytes, framing))),
            Err(ResponseError::RequestFailed(size_error())),
            "{framing:?}"
        );
    }
}

#[test]
fn real_http_header_only_oversize_is_a_size_error_not_a_truncation_error() {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_BOOTSTRAP_RESPONSE_BYTES + 1
    );
    assert_eq!(
        without_retry(|| read_http(headers.as_bytes().to_vec())),
        Err(ResponseError::RequestFailed(size_error()))
    );
}

#[test]
fn real_http_invalid_utf8_and_trailing_data_are_not_retried() {
    for bytes in [b"{\"client_data\":\"\xff\"}".as_slice(), b"{}{}"] {
        assert!(matches!(
            without_retry(|| read_http(reply(bytes, Framing::Length))),
            Err(ResponseError::RequestFailed(_))
        ));
    }
}

#[test]
fn real_http_truncated_and_malformed_chunked_bodies_are_not_retried() {
    for response in [
        b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}".as_slice(),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\n{}\r\ninvalid\r\n",
    ] {
        assert!(matches!(
            without_retry(|| read_http(response.to_vec())),
            Err(ResponseError::RequestFailed(_))
        ));
    }
}

fn status_headers(status: u16) -> Vec<u8> {
    // Status takes precedence over both a huge body declaration and absent body.
    format!(
        "HTTP/1.1 {status} Synthetic\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_BOOTSTRAP_RESPONSE_BYTES + 1
    )
    .into_bytes()
}

#[test]
fn non_401_statuses_keep_their_error_text_and_do_not_retry() {
    for status in [302, 403, 429, 500, 503] {
        assert_eq!(
            without_retry(|| read_http(status_headers(status))),
            Err(ResponseError::RequestFailed(format!(
                "Request failed with status code {status}"
            )))
        );
    }
}

#[test]
fn oauth_401_refreshes_once_and_passes_the_new_token_to_the_retry() {
    let mut tokens = Vec::new();
    let mut refreshes = 0;
    let result = with_oauth_401_retry(
        Some("synthetic-old-token".to_owned()),
        |token| {
            tokens.push(token.clone());
            if tokens.len() == 1 {
                read_http(status_headers(401))
            } else {
                read_http(reply(b"{}", Framing::Length))
            }
        },
        || {
            refreshes += 1;
            Some("synthetic-new-token".to_owned())
        },
        unauthorized,
    );
    assert_eq!(result, Ok(json!({})));
    assert_eq!(refreshes, 1);
    assert_eq!(
        tokens,
        [
            Some("synthetic-old-token".to_owned()),
            Some("synthetic-new-token".to_owned())
        ]
    );
}

#[test]
fn api_key_only_401_does_not_refresh_or_retry() {
    let mut sends = 0;
    let result = with_oauth_401_retry(
        None,
        |token| {
            assert!(token.is_none());
            sends += 1;
            read_http(status_headers(401))
        },
        || panic!("API-key-only 401 must not refresh"),
        unauthorized,
    );
    assert_eq!(result, Err(ResponseError::Unauthorized));
    assert_eq!(sends, 1);
}

#[test]
fn failed_refresh_keeps_the_old_token_and_a_second_401_is_final() {
    let mut sends = 0;
    let mut refreshes = 0;
    let result = with_oauth_401_retry(
        Some("synthetic-old-token".to_owned()),
        |token| {
            assert_eq!(token.as_deref(), Some("synthetic-old-token"));
            sends += 1;
            Err::<Value, _>(ResponseError::Unauthorized)
        },
        || {
            refreshes += 1;
            None
        },
        unauthorized,
    );
    assert_eq!(result, Err(ResponseError::Unauthorized));
    assert_eq!((sends, refreshes), (2, 1));
}

#[test]
fn retry_eligibility_depends_on_token_presence_not_nonempty_contents() {
    // fetch_bootstrap_with historically checks is_none(), not usable scope or
    // nonempty contents, once its initial credential gates have already passed.
    let mut sends = 0;
    let mut refreshes = 0;
    let result = with_oauth_401_retry(
        Some(String::new()),
        |_| {
            sends += 1;
            Err::<Value, _>(ResponseError::Unauthorized)
        },
        || {
            refreshes += 1;
            None
        },
        unauthorized,
    );
    assert_eq!(result, Err(ResponseError::Unauthorized));
    assert_eq!((sends, refreshes), (2, 1));
}

#[test]
fn a_body_error_after_the_401_retry_is_final() {
    let mut sends = 0;
    let mut refreshes = 0;
    let result = with_oauth_401_retry(
        Some("synthetic-old-token".to_owned()),
        |_| {
            sends += 1;
            if sends == 1 {
                Err(ResponseError::Unauthorized)
            } else {
                body_result(MustNotRead, Some(u64::MAX))
            }
        },
        || {
            refreshes += 1;
            Some("synthetic-new-token".to_owned())
        },
        unauthorized,
    );
    assert_eq!(result, Err(ResponseError::RequestFailed(size_error())));
    assert_eq!((sends, refreshes), (2, 1));
}
