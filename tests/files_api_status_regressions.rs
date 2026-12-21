use super::*;
use std::{
    cell::RefCell,
    fs::OpenOptions,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, atomic::AtomicBool, mpsc},
    thread,
    time::Instant,
};

// These tests compile the real files_api module. No status classifier, retry
// callback or HTTP client is replaced. Set NO_PROXY=* before test startup so
// the production client's proxy discovery cannot send even synthetic tokens
// through a host proxy. Never mutate the environment from parallel tests.
const TEST_TIMEOUT: Duration = Duration::from_secs(2);
const FILE_ID: &str = "synthetic-file";
const RELATIVE_PATH: &str = "nested/fixture.bin";
const AUTH_ERROR: &str = "Authentication failed: invalid or missing API key. Run 'codeness auth login' to authenticate, or set the ANTHROPIC_API_KEY environment variable.";

struct Server {
    base_url: String,
    requests: mpsc::Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    release_body: mpsc::Sender<()>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(replies: Vec<Vec<u8>>) -> Self {
        Self::with_held_body(replies, false)
    }

    fn with_held_body(replies: Vec<Vec<u8>>, hold_body: bool) -> Self {
        assert_eq!(
            std::env::var("NO_PROXY").ok().as_deref(),
            Some("*"),
            "local-only safety guard: start the test process with NO_PROXY=*"
        );
        assert!(!replies.is_empty());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, requests) = mpsc::channel();
        let (release_body, release_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut index = 0;
            while !stopped.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "loopback server deadline");
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                // Windows can inherit the listener's nonblocking socket mode.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
                stream.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
                request_tx.send(read_request(&mut stream)).unwrap();
                // Repeat the last reply to capture accidental extra attempts,
                // rather than hiding them behind a closed listening socket.
                let reply = &replies[index.min(replies.len() - 1)];
                index += 1;
                // Early client closure is expected for ignored error bodies.
                let _ = stream.write_all(reply);
                let _ = stream.flush();
                if hold_body {
                    // Headers declare a body, but it cannot arrive/finish until
                    // the caller has returned. A body read must time out; no
                    // brittle elapsed-time assertion is needed to detect it.
                    let _ = release_rx.recv_timeout(Duration::from_secs(4));
                }
            }
        });
        Self {
            base_url,
            requests,
            stop,
            release_body,
            worker: Some(worker),
        }
    }

    fn config(&self) -> FilesApiConfig {
        FilesApiConfig {
            oauth_token: "synthetic-files-api-token".to_owned(),
            base_url: Some(self.base_url.clone()),
            session_id: "synthetic-session".to_owned(),
        }
    }

    fn join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.release_body.send(());
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !thread::panicking() {
                result.expect("loopback server");
            }
        }
    }

    fn finish(mut self, expected_attempts: usize) -> Vec<Vec<u8>> {
        self.join();
        let requests: Vec<_> = self.requests.try_iter().collect();
        assert_eq!(requests.len(), expected_attempts, "HTTP attempt count");
        requests
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.join();
    }
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = stream.read(&mut buffer).expect("read synthetic request");
        assert!(count > 0, "request ended before its declared body");
        bytes.extend_from_slice(&buffer[..count]);
        assert!(bytes.len() <= 128 * 1024, "synthetic request too large");
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                return bytes;
            }
        }
    }
}

fn request_body(request: &[u8]) -> &[u8] {
    let end = request
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    &request[end + 4..]
}

fn header(request: &[u8], wanted: &str) -> String {
    let end = request
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&request[..end]).unwrap();
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case(wanted)
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_else(|| panic!("missing header {wanted}"))
}

fn reply(status: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status} Synthetic\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn hostile_replies(status: u16) -> Vec<Vec<u8>> {
    vec![
        // Missing and truncated fixed-length bodies.
        format!("HTTP/1.1 {status} Synthetic\r\nContent-Length: 37\r\nConnection: close\r\n\r\n").into_bytes(),
        format!("HTTP/1.1 {status} Synthetic\r\nContent-Length: 37\r\nConnection: close\r\n\r\ncut").into_bytes(),
        // Invalid chunk framing, not invalid response headers.
        format!("HTTP/1.1 {status} Synthetic\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nnot-hex\r\n").into_bytes(),
        // Declare 8 GiB without sending or allocating it, even on 32-bit hosts.
        format!("HTTP/1.1 {status} Synthetic\r\nContent-Length: 8589934592\r\nConnection: close\r\n\r\n").into_bytes(),
        reply(status, b"nonempty error body that the caller never consumes"),
    ]
}

fn fast_policy() -> DownloadRetryPolicy {
    DownloadRetryPolicy {
        max_retries: MAX_RETRIES,
        base_delay: Duration::ZERO,
    }
}

// Only files created by this fixture are read by the real uploader. create_new
// prevents an old/real file from being overwritten or mistaken for test input.
struct SyntheticFile {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl SyntheticFile {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = Path::new(r"E:\claudex\test\tmp\opencode");
        assert!(
            directory.is_dir(),
            "approved synthetic-file directory missing"
        );
        let bytes = b"synthetic upload\0\xff\r\nfile contents".to_vec();
        for _ in 0..128 {
            let index = NEXT.fetch_add(1, Ordering::SeqCst);
            let path = directory.join(format!(
                "files-api-status-{}-{index}.bin",
                std::process::id()
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let fixture = Self { path, bytes };
                    file.write_all(&fixture.bytes).unwrap();
                    return fixture;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create synthetic upload: {error}"),
            }
        }
        panic!("could not reserve a unique synthetic upload file")
    }

    fn name(&self) -> &str {
        self.path.to_str().unwrap()
    }
}

impl Drop for SyntheticFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[test]
fn get_non_200_statuses_discard_missing_bad_and_nonempty_bodies() {
    for status in [201, 202, 400, 401, 403, 404, 413, 429, 500, 503] {
        for response in hostile_replies(status) {
            let server = Server::new(vec![response]);
            let outcome = http_get(&server.base_url, &[], TEST_TIMEOUT).unwrap();
            assert_eq!(outcome.status, status);
            assert!(
                outcome.bytes.is_empty(),
                "GET {status} must not collect a body"
            );
            server.finish(1);
        }
    }
}

#[test]
fn post_non_200_201_statuses_discard_missing_bad_and_nonempty_bodies() {
    for status in [202, 400, 401, 403, 404, 413, 429, 500, 503] {
        for response in hostile_replies(status) {
            let server = Server::new(vec![response]);
            let outcome = http_post(
                &server.base_url,
                &[],
                b"synthetic request".to_vec(),
                TEST_TIMEOUT,
            )
            .unwrap();
            assert_eq!(outcome.status, status);
            assert!(
                outcome.bytes.is_empty(),
                "POST {status} must not collect a body"
            );
            server.finish(1);
        }
    }
}

#[test]
fn ignored_status_returns_before_the_server_releases_its_body() {
    for post in [false, true] {
        let status = if post { 413 } else { 401 };
        let headers = hostile_replies(status).remove(3);
        let server = Server::with_held_body(vec![headers], true);
        let outcome = if post {
            http_post(&server.base_url, &[], vec![0, 255], TEST_TIMEOUT)
        } else {
            http_get(&server.base_url, &[], TEST_TIMEOUT)
        }
        .unwrap();
        assert_eq!(outcome.status, status);
        assert!(outcome.bytes.is_empty());
        server.finish(1); // releases the still-incomplete body only now
    }
}

#[test]
fn terminal_download_statuses_remain_specific_and_never_retry() {
    for (status, expected) in [
        (401, AUTH_ERROR.to_owned()),
        (403, format!("Access denied to file: {FILE_ID}")),
        (404, format!("File not found: {FILE_ID}")),
    ] {
        for response in hostile_replies(status) {
            let server = Server::new(vec![response]);
            let error =
                download_file_with_policy(FILE_ID, &server.config(), &fast_policy()).unwrap_err();
            assert_eq!(error.message, expected);
            let requests = server.finish(1);
            assert!(requests[0].starts_with(b"GET /v1/files/synthetic-file/content HTTP/1.1\r\n"));
            assert_eq!(
                header(&requests[0], "authorization"),
                "Bearer synthetic-files-api-token"
            );
        }
    }
}

#[test]
fn terminal_upload_statuses_remain_specific_and_never_retry() {
    let fixture = SyntheticFile::new();
    for (status, expected) in [
        (401, AUTH_ERROR),
        (403, "Access denied for upload"),
        (413, "File too large for upload"),
    ] {
        for response in hostile_replies(status) {
            let server = Server::new(vec![response]);
            assert_eq!(
                upload_file_with_policy(
                    fixture.name(),
                    RELATIVE_PATH,
                    &server.config(),
                    &fast_policy()
                ),
                UploadResult::Failure {
                    path: RELATIVE_PATH.to_owned(),
                    error: expected.to_owned()
                }
            );
            server.finish(1);
        }
    }
}

#[test]
fn retryable_statuses_can_recover_without_reading_their_broken_bodies() {
    let fixture = SyntheticFile::new();
    for status in [400, 408, 429, 500, 503] {
        let broken = hostile_replies(status).remove(1);
        let server = Server::new(vec![
            broken.clone(),
            reply(200, b"download recovered\0\xff"),
        ]);
        assert_eq!(
            download_file_with_policy(FILE_ID, &server.config(), &fast_policy()).unwrap(),
            b"download recovered\0\xff"
        );
        server.finish(2);
        let server = Server::new(vec![
            broken,
            reply(201, br#"{"id":"file-recovered","size_bytes":999999}"#),
        ]);
        assert_eq!(
            upload_file_with_policy(
                fixture.name(),
                RELATIVE_PATH,
                &server.config(),
                &fast_policy()
            ),
            UploadResult::Success {
                path: RELATIVE_PATH.to_owned(),
                file_id: "file-recovered".to_owned(),
                size: fixture.bytes.len() as u64
            }
        );
        let requests = server.finish(2);
        assert_eq!(
            request_body(&requests[0]),
            request_body(&requests[1]),
            "retry must reuse multipart bytes"
        );
    }
    // 404 is terminal for GET but retains its existing retry classification for POST.
    let server = Server::new(vec![
        hostile_replies(404).remove(0),
        reply(200, br#"{"id":"file-after-404"}"#),
    ]);
    assert!(matches!(
        upload_file_with_policy(
            fixture.name(),
            RELATIVE_PATH,
            &server.config(),
            &fast_policy()
        ),
        UploadResult::Success { .. }
    ));
    server.finish(2);
}

#[test]
fn retry_budget_keeps_status_diagnostics_instead_of_body_read_errors() {
    let fixture = SyntheticFile::new();
    for status in [400, 429, 500, 503] {
        let detail = if status >= 500 {
            format!("server error (HTTP {status}): the API is temporarily unavailable")
        } else {
            format!("unexpected response (HTTP {status})")
        };
        for post in [false, true] {
            let server = Server::new(vec![hostile_replies(status).remove(2)]);
            let message = if post {
                match upload_file_with_policy(
                    fixture.name(),
                    RELATIVE_PATH,
                    &server.config(),
                    &fast_policy(),
                ) {
                    UploadResult::Failure { path, error } => {
                        assert_eq!(path, RELATIVE_PATH);
                        error
                    }
                    other => panic!("expected exhausted upload, got {other:?}"),
                }
            } else {
                download_file_with_policy(FILE_ID, &server.config(), &fast_policy())
                    .unwrap_err()
                    .message
            };
            let operation = if post {
                format!("Upload file {RELATIVE_PATH}")
            } else {
                format!("Download file {FILE_ID}")
            };
            assert_eq!(
                message,
                format!(
                    "{operation} failed: {detail} (after 3 attempts; check your network connection and API base URL, or run 'codeness auth status' to verify credentials)"
                )
            );
            server.finish(3);
        }
    }
}

#[test]
fn original_retry_engine_schedule_and_terminal_short_circuit_are_unchanged() {
    // Pin the real engine's injected sleeper, not wall-clock request timing.
    // HTTP integration tests above separately pin the real caller classifiers.
    let sleeps = RefCell::new(Vec::new());
    let attempts = RefCell::new(Vec::new());
    let error = retry_with_backoff_with::<(), _>(
        "synthetic operation",
        &DownloadRetryPolicy::default(),
        &|delay| sleeps.borrow_mut().push(delay),
        |attempt| {
            attempts.borrow_mut().push(attempt);
            Ok(RetryOutcome::Retry(Some("synthetic retry".to_owned())))
        },
    )
    .unwrap_err();
    assert_eq!(*attempts.borrow(), vec![1, 2, 3]);
    assert_eq!(
        *sleeps.borrow(),
        vec![Duration::from_millis(500), Duration::from_millis(1000)]
    );
    assert!(error.message.contains("synthetic retry (after 3 attempts;"));
    sleeps.borrow_mut().clear();
    let mut calls = 0;
    let error = retry_with_backoff_with::<(), _>(
        "synthetic operation",
        &DownloadRetryPolicy::default(),
        &|delay| sleeps.borrow_mut().push(delay),
        |_| {
            calls += 1;
            Err(FilesApiError::new("terminal status"))
        },
    )
    .unwrap_err();
    assert_eq!(error.message, "terminal status");
    assert_eq!(calls, 1);
    assert!(sleeps.borrow().is_empty());
}

#[test]
fn successful_get_preserves_all_binary_bytes_without_adding_a_size_policy() {
    // Deliberately over 1 MiB to catch an accidental generic JSON/error cap.
    // This is not coverage of arbitrarily large successful downloads.
    let mut binary = vec![0xA5; 1024 * 1024 + 257];
    binary[..6].copy_from_slice(&[0, 255, 128, 13, 10, 0]);
    let server = Server::new(vec![reply(200, &binary)]);
    assert_eq!(
        download_file_with_policy(FILE_ID, &server.config(), &fast_policy()).unwrap(),
        binary
    );
    server.finish(1);
}

#[test]
fn successful_post_preserves_response_bytes_and_upload_metadata() {
    let fixture = SyntheticFile::new();
    for status in [200, 201] {
        let metadata =
            "{\"id\":\"file-保留\",\"size_bytes\":999999,\"extra\":{\"keep\":true}}".as_bytes();
        let server = Server::new(vec![reply(status, metadata)]);
        let outcome = http_post(&server.base_url, &[], vec![0, 255], TEST_TIMEOUT).unwrap();
        assert_eq!(outcome.status, status);
        assert_eq!(outcome.bytes, metadata);
        server.finish(1);
        let server = Server::new(vec![reply(status, metadata)]);
        assert_eq!(
            upload_file_with_policy(
                fixture.name(),
                RELATIVE_PATH,
                &server.config(),
                &fast_policy()
            ),
            UploadResult::Success {
                path: RELATIVE_PATH.to_owned(),
                file_id: "file-保留".to_owned(),
                size: fixture.bytes.len() as u64
            }
        );
        let requests = server.finish(1);
        let request = &requests[0];
        assert!(request.starts_with(b"POST /v1/files HTTP/1.1\r\n"));
        assert_eq!(
            header(request, "authorization"),
            "Bearer synthetic-files-api-token"
        );
        assert_eq!(header(request, "anthropic-version"), ANTHROPIC_VERSION);
        assert_eq!(header(request, "anthropic-beta"), FILES_API_BETA_HEADER);
        assert_eq!(
            header(request, "content-length"),
            request_body(request).len().to_string()
        );
        let content_type = header(request, "content-type");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let mut expected = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fixture.bin\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        expected.extend_from_slice(&fixture.bytes);
        expected.extend_from_slice(format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n--{boundary}--\r\n").as_bytes());
        assert_eq!(request_body(request), expected);
    }
}

#[test]
fn successful_status_still_requires_a_complete_body_and_valid_upload_id() {
    for status in [200, 201] {
        let server = Server::new(vec![hostile_replies(status).remove(1)]);
        assert!(http_post(&server.base_url, &[], vec![0], TEST_TIMEOUT).is_err());
        server.finish(1);
    }
    let server = Server::new(vec![hostile_replies(200).remove(0)]);
    assert!(http_get(&server.base_url, &[], TEST_TIMEOUT).is_err());
    server.finish(1);
    let server = Server::new(vec![
        hostile_replies(200).remove(0),
        reply(200, b"after truncated success"),
    ]);
    assert_eq!(
        download_file_with_policy(FILE_ID, &server.config(), &fast_policy()).unwrap(),
        b"after truncated success"
    );
    server.finish(2);
    let fixture = SyntheticFile::new();
    for first in [
        reply(200, b"not json"),
        reply(201, br#"{"size_bytes":17}"#),
        hostile_replies(201).remove(1),
    ] {
        let server = Server::new(vec![
            first,
            reply(201, br#"{"id":"file-after-invalid-metadata"}"#),
        ]);
        assert_eq!(
            upload_file_with_policy(
                fixture.name(),
                RELATIVE_PATH,
                &server.config(),
                &fast_policy()
            ),
            UploadResult::Success {
                path: RELATIVE_PATH.to_owned(),
                file_id: "file-after-invalid-metadata".to_owned(),
                size: fixture.bytes.len() as u64
            }
        );
        server.finish(2);
    }
}
