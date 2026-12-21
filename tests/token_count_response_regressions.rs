use super::*;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Instant,
};

use reqwest::{Client, StatusCode, redirect::Policy};
use serde_json::json;

const BODY: &[u8] = br#"{"input_tokens":17}"#;

#[derive(Clone, Copy, Debug)]
enum Framing {
    Length,
    Chunked,
    Close,
}

fn headers(status: u16, framing: Framing, length: usize) -> Vec<u8> {
    let mut bytes = format!("HTTP/1.1 {status} Synthetic\r\nConnection: close\r\n").into_bytes();
    match framing {
        Framing::Length => {
            bytes.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
        }
        Framing::Chunked => bytes.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
        Framing::Close => {}
    }
    bytes.extend_from_slice(b"\r\n");
    bytes
}

fn write_chunk(stream: &mut impl Write, framing: Framing, bytes: &[u8]) -> std::io::Result<()> {
    if matches!(framing, Framing::Chunked) {
        write!(stream, "{:x}\r\n", bytes.len())?;
        stream.write_all(bytes)?;
        stream.write_all(b"\r\n")
    } else {
        stream.write_all(bytes)
    }
}

fn reply(body: &[u8], framing: Framing) -> Vec<u8> {
    let mut bytes = headers(200, framing, body.len());
    for chunk in body.chunks(8191) {
        write_chunk(&mut bytes, framing, chunk).unwrap();
    }
    if matches!(framing, Framing::Chunked) {
        bytes.extend_from_slice(b"0\r\n\r\n");
    }
    bytes
}

fn padded_body(size: usize) -> Vec<u8> {
    assert!(size >= BODY.len());
    let mut bytes = BODY.to_vec();
    bytes.resize(size, b' ');
    bytes
}

fn stopped(stop: &mpsc::Receiver<()>, delay: Duration) -> bool {
    !matches!(
        stop.recv_timeout(delay),
        Err(mpsc::RecvTimeoutError::Timeout)
    )
}

#[derive(Debug)]
struct Observation {
    // An Err is a send failure; Ok(None) is a final body/status failure after
    // receiving headers, not an early send timeout mistaken for a body timeout.
    result: Result<Option<Value>, reqwest::Error>,
    status: Option<StatusCode>,
    elapsed: Duration,
    progress: usize,
}

// Every request goes through the production sender. The fixture deliberately
// gives the async client a longer total timeout and NEVER sets request.timeout.
// All sockets are loopback, proxies/redirects are disabled, and every worker is
// scoped/joined with bounded accept, socket and stop waits, including unwinding.
fn exchange(
    budget: Duration,
    serve: impl FnOnce(&mut TcpStream, mpsc::Receiver<()>) -> usize + Send,
) -> Observation {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!(
        "http://{}/count_tokens?beta=true",
        listener.local_addr().unwrap()
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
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
                        assert!(Instant::now() < deadline, "expected async count request");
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
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = stream.read(&mut buffer).expect("request headers");
                assert!(count > 0);
                request.extend_from_slice(&buffer[..count]);
                assert!(request.len() <= 16 * 1024);
            }
            assert!(request.starts_with(b"POST /count_tokens?beta=true HTTP/1.1\r\n"));
            let text = String::from_utf8(request).unwrap().to_ascii_lowercase();
            for header in [
                "authorization: bearer synthetic-token",
                "anthropic-beta: synthetic-beta",
                "x-test-preserved: synthetic-value",
                "user-agent: synthetic-async-count-client",
            ] {
                assert!(text.contains(header), "missing {header}");
            }
            serve(&mut stream, stop_rx)
        });
        let request = runtime.block_on(async {
            let client = Client::builder()
                .no_proxy()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(10))
                .user_agent("synthetic-async-count-client")
                .build()
                .unwrap();
            client
                .post(endpoint)
                .bearer_auth("synthetic-token")
                .header("anthropic-beta", "synthetic-beta")
                .header("x-test-preserved", "synthetic-value")
        });
        let mut status = None;
        let started = Instant::now();
        let result = runtime.block_on(async {
            let response = send(request, budget).await?;
            status = Some(response.status());
            Ok(read(response).await)
        });
        let elapsed = started.elapsed();
        // Capture return time first, then release and join the peer. No test
        // waits for the drip script to finish before measuring cancellation.
        let _ = stop_tx.send(());
        let progress = worker.join().expect("async count peer");
        Observation {
            result,
            status,
            elapsed,
            progress,
        }
    })
}

fn static_reply(bytes: Vec<u8>) -> Observation {
    exchange(Duration::from_secs(3), move |stream, _stop| {
        // Early rejection can close the response before the write completes.
        let _ = stream.write_all(&bytes);
        0
    })
}

fn successful_body(observation: Observation) -> Option<Value> {
    assert_eq!(observation.status, Some(StatusCode::OK));
    observation
        .result
        .expect("send must succeed before body handling")
}

#[test]
fn small_and_exact_boundaries_work_for_length_chunked_and_eof_bodies() {
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        for size in [BODY.len(), MAX_RESPONSE_BYTES - 1, MAX_RESPONSE_BYTES] {
            assert_eq!(
                successful_body(static_reply(reply(&padded_body(size), framing))),
                Some(json!({"input_tokens": 17})),
                "{framing:?}, {size}"
            );
        }
    }
}

#[test]
fn exact_limit_can_be_json_content_not_only_whitespace() {
    let prefix = br#"{"input_tokens":17,"unknown":""#;
    let suffix = br#""}"#;
    let mut body = prefix.to_vec();
    body.resize(MAX_RESPONSE_BYTES - suffix.len(), b'x');
    body.extend_from_slice(suffix);
    let value = successful_body(static_reply(reply(&body, Framing::Length))).unwrap();
    assert_eq!(value["input_tokens"], 17);
    assert_eq!(
        value["unknown"].as_str().unwrap().len(),
        MAX_RESPONSE_BYTES - prefix.len() - suffix.len()
    );
}

#[test]
fn one_byte_over_is_rejected_including_valid_json_plus_whitespace() {
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        assert_eq!(
            successful_body(static_reply(reply(
                &padded_body(MAX_RESPONSE_BYTES + 1),
                framing
            ))),
            None,
            "{framing:?}"
        );
    }
}

#[test]
fn cumulative_oversize_does_not_wait_for_eof_or_the_final_chunk() {
    for framing in [Framing::Chunked, Framing::Close] {
        let observation = exchange(Duration::from_secs(3), move |stream, stop| {
            stream.write_all(&headers(200, framing, 0)).unwrap();
            for chunk in padded_body(MAX_RESPONSE_BYTES + 1).chunks(8191) {
                if write_chunk(stream, framing, chunk).is_err() {
                    return 1;
                }
            }
            // No chunk terminator and no EOF until after the reader returns.
            usize::from(stopped(&stop, Duration::from_secs(5)))
        });
        assert!(
            observation.elapsed < Duration::from_secs(2),
            "{observation:?}"
        );
        assert_eq!(observation.progress, 1);
        assert_eq!(successful_body(observation), None);
    }
}

#[test]
fn oversized_content_length_is_rejected_before_waiting_for_body() {
    let observation = exchange(Duration::from_secs(2), |stream, stop| {
        stream
            .write_all(&headers(200, Framing::Length, MAX_RESPONSE_BYTES + 1))
            .unwrap();
        usize::from(stopped(&stop, Duration::from_secs(5)))
    });
    assert!(
        observation.elapsed < Duration::from_secs(1),
        "{:?}",
        observation.elapsed
    );
    assert_eq!(observation.progress, 1);
    assert_eq!(successful_body(observation), None);
}

#[test]
fn non_success_statuses_are_returned_by_sender_and_bodies_stay_unread() {
    for status in [302, 401, 403, 429, 503] {
        let observation = exchange(Duration::from_secs(2), move |stream, stop| {
            stream
                .write_all(&headers(status, Framing::Length, 100))
                .unwrap();
            usize::from(stopped(&stop, Duration::from_secs(5)))
        });
        assert_eq!(observation.status.unwrap().as_u16(), status);
        assert_eq!(observation.result.unwrap(), None);
        assert_eq!(observation.progress, 1);
        assert!(
            observation.elapsed < Duration::from_secs(1),
            "{status}: {:?}",
            observation.elapsed
        );
    }
}

#[test]
fn invalid_utf8_in_unknown_metadata_is_not_lossily_accepted() {
    for invalid in [
        b"\xff".as_slice(),
        b"\x80",
        b"\xc0\xaf",
        b"\xed\xa0\x80",
        b"\xf4\x90\x80\x80",
    ] {
        let mut body = br#"{"input_tokens":17,"unknown":""#.to_vec();
        body.extend_from_slice(invalid);
        body.extend_from_slice(br#""}"#);
        assert_eq!(
            successful_body(static_reply(reply(&body, Framing::Chunked))),
            None
        );
    }
}

#[test]
fn valid_multibyte_metadata_and_real_replacement_character_are_preserved() {
    for text in ["ASCII", "é", "中文", "🦀", "\u{fffd}"] {
        let expected = json!({"input_tokens":17,"unknown":text});
        assert_eq!(
            successful_body(static_reply(reply(
                &serde_json::to_vec(&expected).unwrap(),
                Framing::Close
            ))),
            Some(expected)
        );
    }
}

#[test]
fn unicode_can_span_http_chunk_boundaries() {
    let expected = json!({"input_tokens":17,"unknown":"é中🦀\u{fffd}"});
    let mut bytes = headers(200, Framing::Chunked, 0);
    for byte in serde_json::to_vec(&expected).unwrap() {
        write_chunk(&mut bytes, Framing::Chunked, &[byte]).unwrap();
    }
    bytes.extend_from_slice(b"0\r\n\r\n");
    assert_eq!(successful_body(static_reply(bytes)), Some(expected));
}

#[test]
fn json_must_be_complete_and_not_have_trailing_data() {
    for body in [
        b"".as_slice(),
        b"{",
        b"not json",
        b"{}{}",
        b"{} trailing",
        b"{}\0",
    ] {
        assert_eq!(
            successful_body(static_reply(reply(body, Framing::Length))),
            None
        );
    }
}

#[test]
fn read_errors_after_a_complete_json_prefix_are_final() {
    for bytes in [
        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 100\r\n\r\n{\"input_tokens\":17}".as_slice(),
        b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n13\r\n{\"input_tokens\":17}\r\ninvalid\r\n",
    ] {
        assert_eq!(successful_body(static_reply(bytes.to_vec())), None);
    }
}

#[test]
fn leaf_returns_values_unchanged_for_the_original_parent_numeric_helper() {
    // Interpretation is deliberately left at the API call site. Do not move or
    // reimplement its numeric helper in this response leaf or in this harness.
    for expected in [
        json!({"input_tokens":0}),
        json!({"input_tokens":17}),
        json!({"input_tokens":1.1}),
        json!({"input_tokens":-2}),
        json!({"input_tokens":u64::MAX}),
        json!({"input_tokens":"17"}),
        json!({"input_tokens":null}),
        json!({"input_tokens":true}),
        json!({}),
        json!([]),
    ] {
        assert_eq!(
            successful_body(static_reply(reply(
                &serde_json::to_vec(&expected).unwrap(),
                Framing::Length
            ))),
            Some(expected)
        );
    }
}

#[test]
fn captured_budget_also_applies_before_response_headers() {
    let observation = exchange(Duration::from_millis(250), |stream, stop| {
        if stopped(&stop, Duration::from_millis(800)) {
            return 0;
        }
        let _ = stream.write_all(&reply(BODY, Framing::Length));
        1
    });
    assert!(observation.status.is_none());
    let error = observation
        .result
        .expect_err("request should time out before headers");
    assert!(error.is_timeout());
    assert_eq!(observation.progress, 0);
}

#[test]
fn slow_drip_uses_the_shared_sender_captured_budget_not_client_default() {
    const DRIPS: usize = 80;
    for framing in [Framing::Length, Framing::Chunked, Framing::Close] {
        // Valid JSON plus only 80 spaces; 25-ms gaps < 500-ms budget, total 4T.
        let observation = exchange(Duration::from_millis(500), move |stream, stop| {
            stream
                .write_all(&headers(200, framing, BODY.len() + DRIPS))
                .unwrap();
            write_chunk(stream, framing, BODY).unwrap();
            let mut progress = 0;
            for _ in 0..DRIPS {
                if stopped(&stop, Duration::from_millis(25))
                    || write_chunk(stream, framing, b" ").is_err()
                {
                    return progress;
                }
                progress += 1;
            }
            if matches!(framing, Framing::Chunked) {
                let _ = stream.write_all(b"0\r\n\r\n");
            }
            progress
        });
        assert!(
            observation.progress > 0 && observation.progress < DRIPS,
            "{framing:?}: {observation:?}"
        );
        assert!(
            observation.elapsed < Duration::from_secs(3),
            "{observation:?}"
        );
        assert_eq!(successful_body(observation), None);
    }
}

#[test]
fn deadline_interrupts_a_read_after_a_last_chunk_at_eighty_percent() {
    let observation = exchange(Duration::from_secs(1), |stream, stop| {
        stream.write_all(&headers(200, Framing::Close, 0)).unwrap();
        stream.write_all(BODY).unwrap();
        if stopped(&stop, Duration::from_millis(800)) || stream.write_all(b" ").is_err() {
            return 0;
        }
        stopped(&stop, Duration::from_secs(4));
        1
    });
    assert_eq!(observation.progress, 1, "near-deadline chunk not reached");
    // Half a second of scheduling slack, still below the fake post-read check's
    // 1.8-second extra wait. The async request timer must interrupt the await.
    assert!(
        observation.elapsed < Duration::from_millis(1500),
        "{observation:?}"
    );
    assert_eq!(successful_body(observation), None);
}

#[test]
fn header_delay_and_body_share_one_network_budget() {
    let observation = exchange(Duration::from_secs(1), |stream, stop| {
        if stopped(&stop, Duration::from_millis(600)) {
            return 0;
        }
        stream.write_all(&headers(200, Framing::Close, 0)).unwrap();
        stream.write_all(BODY).unwrap();
        if stopped(&stop, Duration::from_millis(800)) {
            1
        } else {
            2
        }
    });
    assert_eq!(
        observation.progress, 1,
        "must finish after headers and before EOF"
    );
    assert_eq!(successful_body(observation), None);
}

#[test]
fn quick_drip_control_completes_within_the_captured_budget() {
    let observation = exchange(Duration::from_secs(1), |stream, stop| {
        stream
            .write_all(&headers(200, Framing::Chunked, 0))
            .unwrap();
        write_chunk(stream, Framing::Chunked, BODY).unwrap();
        for _ in 0..3 {
            if stopped(&stop, Duration::from_millis(25)) {
                return 0;
            }
            write_chunk(stream, Framing::Chunked, b" ").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        3
    });
    assert_eq!(observation.progress, 3);
    assert_eq!(
        successful_body(observation),
        Some(json!({"input_tokens":17}))
    );
}
