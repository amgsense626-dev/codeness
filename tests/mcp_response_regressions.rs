use super::*;
use std::{
    cell::Cell,
    io::{self, Cursor, Read, Write},
    net::{TcpListener, TcpStream},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Instant,
};

use reqwest::{blocking::Client, redirect::Policy};
use serde_json::{Value, json};

// Only loopback sockets, synthetic headers and in-memory bytes. No tempfile,
// credentials, environment mutation, real endpoints or replacement reader.
struct Server {
    url: String,
    request: mpsc::Receiver<String>,
    stop: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(handler: impl FnOnce(TcpStream, mpsc::Receiver<()>) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!(
            "http://{}/v1/mcp_servers?limit=1000",
            listener.local_addr().unwrap()
        );
        let (stop, cancel) = mpsc::channel();
        let (sender, request) = mpsc::channel();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut stream = loop {
                if cancel.try_recv().is_ok() {
                    return;
                }
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "request did not arrive");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
                assert!(headers.len() <= 16 * 1024, "request headers too large");
            }
            sender.send(String::from_utf8(headers).unwrap()).unwrap();
            handler(stream, cancel);
        });
        Self {
            url,
            request,
            stop,
            worker: Some(worker),
        }
    }

    fn reply(bytes: Vec<u8>) -> Self {
        Self::new(move |mut stream, _| {
            // The capped reader may intentionally close before the reply ends.
            let _ = stream.write_all(&bytes);
        })
    }

    fn hold_body(headers: String) -> Self {
        Self::new(move |mut stream, cancel| {
            stream.write_all(headers.as_bytes()).unwrap();
            let _ = cancel.recv_timeout(Duration::from_secs(8));
        })
    }

    fn request(&self) -> String {
        self.request.recv_timeout(Duration::from_secs(2)).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("loopback server failed");
            }
        }
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        // Deliberately longer: the production leaf must impose its own 5s
        // total request deadline, not inherit this client's read timeout.
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

fn receive(server: &Server) -> Result<Value, ClaudeAiMcpFetchError> {
    fetch(client().get(&server.url))
}

fn reply(status: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn padded(length: usize) -> Vec<u8> {
    let mut body = br#"{"data":[]}"#.to_vec();
    assert!(length >= body.len());
    body.resize(length, b' ');
    body
}

fn assert_too_large(result: Result<Value, ClaudeAiMcpFetchError>) {
    match result.unwrap_err() {
        ClaudeAiMcpFetchError::Body(error) => {
            assert_eq!(
                error,
                format!("response body exceeds {MAX_MCP_METADATA_BODY_BYTES} bytes")
            );
        }
        error => panic!("expected size rejection, got {error:?}"),
    }
}

struct MustNotRead;

impl Read for MustNotRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("body must not be read");
    }
}

#[test]
fn non_success_status_never_reads_or_checks_the_error_body() {
    for status in [199, 300, 401, 403, 404, 500] {
        let result: Result<Value, _> = read_metadata(
            status,
            Some(MAX_MCP_METADATA_BODY_BYTES as u64 + 1),
            MustNotRead,
        );
        assert_eq!(result.unwrap_err(), ClaudeAiMcpFetchError::Status(status));
    }
}

#[test]
fn declared_oversize_never_reads_the_success_body() {
    assert_too_large(read_metadata(
        200,
        Some(MAX_MCP_METADATA_BODY_BYTES as u64 + 1),
        MustNotRead,
    ));
}

#[test]
fn actual_limit_stops_at_l_plus_one_even_with_a_small_declared_length() {
    struct Counted {
        body: Cursor<Vec<u8>>,
        read: Rc<Cell<usize>>,
    }
    impl Read for Counted {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = self.body.read(output)?;
            self.read.set(self.read.get() + count);
            Ok(count)
        }
    }
    let read = Rc::new(Cell::new(0));
    // Reader-level adversarial length input, not a claim that HTTP framing
    // exposes bytes beyond a smaller Content-Length as the same response.
    assert_too_large(read_metadata(
        200,
        Some(10),
        Counted {
            body: Cursor::new(padded(MAX_MCP_METADATA_BODY_BYTES + 8192)),
            read: read.clone(),
        },
    ));
    assert_eq!(read.get(), MAX_MCP_METADATA_BODY_BYTES + 1);
}

#[test]
fn small_metadata_preserves_unicode_and_the_supplied_request() {
    let body = r#"{"data":[{"id":"one","display_name":"café","url":"https://example.invalid/mcp"}],"has_more":false}"#.as_bytes();
    let server = Server::reply(reply("201 Created", body));
    let value: Value = fetch(
        client()
            .get(&server.url)
            .header("x-mcp-response-fixture", "synthetic"),
    )
    .unwrap();
    assert_eq!(value["data"][0]["display_name"], "café");
    let request = server.request().to_ascii_lowercase();
    assert!(request.starts_with("get /v1/mcp_servers?limit=1000 http/1.1\r\n"));
    assert!(request.contains("x-mcp-response-fixture: synthetic\r\n"));
}

#[test]
fn exact_l_and_l_minus_one_with_content_length_are_accepted() {
    for length in [MAX_MCP_METADATA_BODY_BYTES - 1, MAX_MCP_METADATA_BODY_BYTES] {
        let server = Server::reply(reply("200 OK", &padded(length)));
        assert_eq!(receive(&server).unwrap(), json!({"data":[]}));
    }
}

#[test]
fn declared_l_plus_one_is_rejected_without_waiting_for_a_stalled_body() {
    let server = Server::hold_body(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_MCP_METADATA_BODY_BYTES + 1
    ));
    let started = Instant::now();
    assert_too_large(receive(&server));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn chunked_l_is_accepted_and_chunked_l_plus_one_is_rejected() {
    for length in [MAX_MCP_METADATA_BODY_BYTES, MAX_MCP_METADATA_BODY_BYTES + 1] {
        let body = padded(length);
        let mut bytes =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for chunk in body.chunks(16 * 1024) {
            bytes.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            bytes.extend_from_slice(chunk);
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(b"0\r\n\r\n");
        let server = Server::reply(bytes);
        let result = receive(&server);
        if length == MAX_MCP_METADATA_BODY_BYTES {
            assert_eq!(result.unwrap(), json!({"data":[]}));
        } else {
            assert_too_large(result);
        }
    }
}

#[test]
fn eof_delimited_body_also_enforces_the_actual_limit() {
    for length in [MAX_MCP_METADATA_BODY_BYTES, MAX_MCP_METADATA_BODY_BYTES + 1] {
        let mut bytes = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        bytes.extend_from_slice(&padded(length));
        let server = Server::reply(bytes);
        let result = receive(&server);
        if length == MAX_MCP_METADATA_BODY_BYTES {
            assert_eq!(result.unwrap(), json!({"data":[]}));
        } else {
            assert_too_large(result);
        }
    }
}

#[test]
fn invalid_utf8_inside_each_metadata_field_is_not_repaired() {
    for field in ["id", "display_name", "url"] {
        let mut body =
            br#"{"data":[{"id":"one","display_name":"name","url":"https://example.invalid/mcp"}]}"#
                .to_vec();
        let marker = format!("\"{field}\":\"");
        let value_start = body
            .windows(marker.len())
            .position(|part| part == marker.as_bytes())
            .unwrap()
            + marker.len();
        body[value_start] = 0xff;
        let server = Server::reply(reply("200 OK", &body));
        assert!(matches!(
            receive(&server),
            Err(ClaudeAiMcpFetchError::Body(_))
        ));
    }
}

#[test]
fn strict_utf8_also_covers_values_the_callers_schema_would_ignore() {
    let result: Result<serde::de::IgnoredAny, _> =
        read_metadata(200, None, Cursor::new(b"{\"ignored\":\"\xff\"}"));
    assert!(matches!(result, Err(ClaudeAiMcpFetchError::Body(_))));
}

#[test]
fn malformed_json_and_empty_success_are_body_errors() {
    for body in [b"{broken".as_slice(), b""] {
        let server = Server::reply(reply("200 OK", body));
        assert!(matches!(
            receive(&server),
            Err(ClaudeAiMcpFetchError::Body(_))
        ));
    }
}

#[test]
fn truncated_declared_body_is_not_accepted_as_complete_json() {
    let body = br#"{"data":[]}"#;
    let mut bytes = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len() + 1
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    let server = Server::reply(bytes);
    assert!(matches!(
        receive(&server),
        Err(ClaudeAiMcpFetchError::Transport(_))
    ));
}

#[test]
fn invalid_content_length_is_a_transport_error() {
    let server = Server::reply(
        b"HTTP/1.1 200 OK\r\nContent-Length: invalid\r\nConnection: close\r\n\r\n".to_vec(),
    );
    assert!(matches!(
        receive(&server),
        Err(ClaudeAiMcpFetchError::Transport(_))
    ));
}

#[test]
fn http_non_success_returns_status_without_waiting_for_the_body() {
    for status in [401, 500] {
        let server = Server::hold_body(format!(
            "HTTP/1.1 {status} Error\r\nContent-Length: 99999999\r\nConnection: close\r\n\r\n"
        ));
        let started = Instant::now();
        assert_eq!(
            receive(&server).unwrap_err(),
            ClaudeAiMcpFetchError::Status(status)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn slow_drip_uses_one_five_second_deadline_for_headers_and_body() {
    let chunks = Arc::new(AtomicUsize::new(0));
    let written = chunks.clone();
    let server = Server::new(move |mut stream, cancel| {
        // Both phases individually finish within 5s, but together exceed 5s.
        // Every body chunk arrives well inside a per-read timeout. A reader
        // that resets the budget would accept this valid JSON at about 6.1s.
        if cancel.recv_timeout(Duration::from_millis(2500)).is_ok() {
            return;
        }
        let initial = br#"{"data":[]}"#;
        let headers = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
            initial.len()
        );
        stream.write_all(headers.as_bytes()).unwrap();
        stream.write_all(initial).unwrap();
        stream.write_all(b"\r\n").unwrap();
        for _ in 0..9 {
            if cancel.recv_timeout(Duration::from_millis(400)).is_ok() {
                return;
            }
            if stream.write_all(b"1\r\n \r\n").is_err() {
                return;
            }
            written.fetch_add(1, Ordering::SeqCst);
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    });
    let started = Instant::now();
    let result: Result<Value, _> =
        fetch(client().get(&server.url).timeout(Duration::from_secs(30)));
    let elapsed = started.elapsed();
    assert!(matches!(result, Err(ClaudeAiMcpFetchError::Transport(_))));
    assert!(
        chunks.load(Ordering::SeqCst) >= 2,
        "body reads must have begun"
    );
    assert!(
        elapsed >= Duration::from_secs(4),
        "must reach the total deadline"
    );
    assert!(
        elapsed < Duration::from_secs(7),
        "must not reset the read budget"
    );
}
