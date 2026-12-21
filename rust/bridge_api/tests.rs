// Tests for the bridge HTTP/API port.
//
// Every request goes to a loopback mock server (`127.0.0.1:0`); no test
// touches a real provider or the network beyond the loopback socket.

use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Loopback mock server
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockResponse {
    status: u16,
    body: String,
    delay: Duration,
}

impl MockResponse {
    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            delay: Duration::ZERO,
        }
    }

    fn delayed(status: u16, body: impl Into<String>, delay: Duration) -> Self {
        Self {
            status,
            body: body.into(),
            delay,
        }
    }
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("request body is not JSON: {error}: {}", self.body))
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn new(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("the mock listener is non-blocking");
        let address = listener.local_addr().expect("mock server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let collected = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            let mut index = 0;
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        // Windows inherits the listener's non-blocking flag on
                        // accepted sockets, so a direct `read` would return
                        // WouldBlock before the client's bytes arrive.
                        socket
                            .set_nonblocking(false)
                            .expect("mock socket is blocking");
                        socket
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .expect("mock socket read timeout");
                        let Some(request) = read_http_request(&mut socket) else {
                            continue;
                        };
                        collected.lock().unwrap().push(request);
                        let response = responses.get(index).cloned().unwrap_or_else(|| {
                            MockResponse::json(500, r#"{"error":{"message":"unexpected request"}}"#)
                        });
                        index += 1;
                        if !sleep_with_shutdown(response.delay, &stop) {
                            break;
                        }
                        let _ = write_http_response(&mut socket, &response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sleep_with_shutdown(duration: Duration, stop: &AtomicBool) -> bool {
    let started = Instant::now();
    while started.elapsed() < duration {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    !stop.load(Ordering::SeqCst)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_http_request(socket: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_end = buffer.len().min(body_start + content_length);
    let body = String::from_utf8_lossy(&buffer[body_start..body_end]).into_owned();
    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_http_response(socket: &mut TcpStream, response: &MockResponse) -> std::io::Result<()> {
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        410 => "Gone",
        429 => "Too Many Requests",
        _ => "Status",
    };
    let bytes = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        response.status,
        reason,
        response.body.len(),
        response.body
    );
    socket.write_all(bytes.as_bytes())?;
    socket.flush()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn debug_sink() -> (Arc<Mutex<Vec<String>>>, Box<dyn Fn(&str) + Send + Sync>) {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&messages);
    let sink: Box<dyn Fn(&str) + Send + Sync> = Box::new(move |message: &str| {
        collected.lock().unwrap().push(message.to_owned());
    });
    (messages, sink)
}

fn client_with_token(base_url: &str, token: Option<&str>) -> BridgeApiClient {
    let token = token.map(str::to_owned);
    BridgeApiClient::new(BridgeApiDeps::new(
        base_url,
        "1.2.3",
        Box::new(move || token.clone()),
    ))
}

fn config() -> BridgeConfig {
    BridgeConfig {
        dir: "/tmp/repo".to_owned(),
        machine_name: "machine".to_owned(),
        branch: "main".to_owned(),
        git_repo_url: Some("https://example.com/repo.git".to_owned()),
        max_sessions: 4,
        bridge_id: "bridge-1".to_owned(),
        worker_type: "claude_code".to_owned(),
        ..BridgeConfig::default()
    }
}

fn work_response() -> &'static str {
    r#"{"id":"work_1","type":"work","environment_id":"env_1","state":"running","data":{"type":"session","id":"sess_1"},"secret":"payload","created_at":"2026-01-01T00:00:00Z"}"#
}

fn dead_base_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a disposable listener");
    let address = listener.local_addr().expect("disposable address");
    drop(listener);
    format!("http://{address}")
}

fn messages_contain(messages: &Mutex<Vec<String>>, needle: &str) -> bool {
    messages
        .lock()
        .unwrap()
        .iter()
        .any(|message| message.contains(needle))
}

/// Run `run` with a thread-local code-session log sink and return both the
/// result and the captured diagnostics.
fn capture_code_session_log<T>(run: impl FnOnce() -> T) -> (T, Vec<String>) {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&messages);
    let sink: std::rc::Rc<dyn Fn(&str)> = std::rc::Rc::new(move |message: &str| {
        captured.lock().unwrap().push(message.to_owned());
    });
    let result = with_code_session_debug_sink(sink, run);
    let messages = messages.lock().unwrap().clone();
    (result, messages)
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

#[test]
fn registration_posts_the_legacy_wire_shape_and_headers() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"environment_id":"env_1","environment_secret":"secret_value"}"#,
    )]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token-abc".to_owned())),
    );
    deps.on_debug = Some(sink);
    deps.get_trusted_device_token = Some(Box::new(|| Some("device-xyz".to_owned())));
    let client = BridgeApiClient::new(deps);

    let registered = client.register_bridge_environment(&config()).unwrap();
    assert_eq!(registered.environment_id, "env_1");
    assert_eq!(registered.environment_secret, "secret_value");

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "one registration request");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/environments/bridge");
    assert_eq!(request.header("authorization"), Some("Bearer token-abc"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(
        request.header("accept"),
        Some("application/json, text/plain, */*")
    );
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        request.header("anthropic-beta"),
        Some("environments-2025-11-01")
    );
    assert_eq!(
        request.header("x-environment-runner-version"),
        Some("1.2.3")
    );
    assert_eq!(request.header("x-trusted-device-token"), Some("device-xyz"));
    assert_eq!(
        request.body,
        "{\"machine_name\":\"machine\",\"directory\":\"/tmp/repo\",\"branch\":\"main\",\"git_repo_url\":\"https://example.com/repo.git\",\"max_sessions\":4,\"metadata\":{\"worker_type\":\"claude_code\"}}"
    );

    assert!(messages_contain(
        &messages,
        "[bridge:api] POST /v1/environments/bridge bridgeId=bridge-1"
    ));
    assert!(messages_contain(
        &messages,
        "[bridge:api] POST /v1/environments/bridge -> 200 environment_id=env_1"
    ));
    assert!(messages_contain(&messages, "[bridge:api] >>> "));
    // The response secret is short (<16 chars) and is redacted in the debug
    // body, exactly like `debugBody`.
    assert!(messages_contain(
        &messages,
        "\"environment_secret\":\"[REDACTED]\""
    ));
}

#[test]
fn registration_sends_null_git_repo_url_and_omits_an_empty_reuse_id() {
    let server = MockServer::new(vec![
        MockResponse::json(
            200,
            r#"{"environment_id":"env_1","environment_secret":"x"}"#,
        ),
        MockResponse::json(
            200,
            r#"{"environment_id":"env_2","environment_secret":"y"}"#,
        ),
    ]);
    let client = client_with_token(&server.base_url, Some("token"));

    let mut without_remote = config();
    without_remote.git_repo_url = None;
    without_remote.reuse_environment_id = Some(String::new());
    client.register_bridge_environment(&without_remote).unwrap();

    let mut with_reuse = config();
    with_reuse.reuse_environment_id = Some("env_old".to_owned());
    client.register_bridge_environment(&with_reuse).unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].json()["git_repo_url"],
        Value::Null,
        "a null git_repo_url is sent as JSON null, not omitted: {}",
        requests[0].body
    );
    assert!(
        requests[0].json().get("environment_id").is_none(),
        "an empty reuse id is falsy in legacy and must be omitted: {}",
        requests[0].body
    );
    assert_eq!(requests[1].json()["environment_id"], "env_old");
}

#[test]
fn registration_without_a_token_throws_the_login_instruction_and_sends_nothing() {
    let server = MockServer::new(vec![]);
    let client = client_with_token(&server.base_url, None);

    let error = client.register_bridge_environment(&config()).unwrap_err();
    assert_eq!(error.message(), BRIDGE_LOGIN_INSTRUCTION);
    assert_eq!(error.code(), None);
    assert!(error.fatal().is_none());
    assert_eq!(server.request_count(), 0);
}

#[test]
fn a_401_refreshes_the_token_once_and_retries_with_the_fresh_one() {
    let server = MockServer::new(vec![
        MockResponse::json(401, r#"{"error":{"message":"stale","type":"auth"}}"#),
        MockResponse::json(
            200,
            r#"{"environment_id":"env_1","environment_secret":"secret"}"#,
        ),
    ]);
    let tokens = Arc::new(Mutex::new(vec![
        "stale-token".to_owned(),
        "fresh-token".to_owned(),
    ]));
    let index = Arc::new(AtomicUsize::new(0));
    let get_token = {
        let tokens = Arc::clone(&tokens);
        let index = Arc::clone(&index);
        Box::new(move || {
            tokens
                .lock()
                .unwrap()
                .get(index.fetch_add(1, Ordering::SeqCst))
                .cloned()
        })
    };
    let refreshed_with = Arc::new(Mutex::new(Vec::new()));
    let on_auth = {
        let refreshed_with = Arc::clone(&refreshed_with);
        Box::new(move |stale: &str| {
            refreshed_with.lock().unwrap().push(stale.to_owned());
            true
        })
    };
    let (messages, sink) = debug_sink();
    let client = BridgeApiClient::new(BridgeApiDeps {
        base_url: server.base_url.clone(),
        get_access_token: get_token,
        runner_version: "1.2.3".to_owned(),
        on_debug: Some(sink),
        on_auth_401: Some(on_auth),
        get_trusted_device_token: None,
    });

    client.register_bridge_environment(&config()).unwrap();

    assert_eq!(*refreshed_with.lock().unwrap(), vec!["stale-token"]);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer stale-token")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer fresh-token")
    );
    assert!(messages_contain(
        &messages,
        "Registration: 401 received, attempting token refresh"
    ));
    assert!(messages_contain(
        &messages,
        "Registration: Token refreshed, retrying request"
    ));
}

#[test]
fn a_401_after_the_refresh_retry_raises_the_fatal_auth_error_from_the_first_response() {
    let server = MockServer::new(vec![
        MockResponse::json(
            401,
            r#"{"error":{"message":"first failure","type":"environment_expired"}}"#,
        ),
        MockResponse::json(
            401,
            r#"{"error":{"message":"second failure","type":"other"}}"#,
        ),
    ]);
    let tokens = vec!["stale".to_owned(), "fresh".to_owned()];
    let index = Arc::new(AtomicUsize::new(0));
    let get_token = {
        let index = Arc::clone(&index);
        Box::new(move || tokens.get(index.fetch_add(1, Ordering::SeqCst)).cloned())
    };
    let (messages, sink) = debug_sink();
    let client = BridgeApiClient::new(BridgeApiDeps {
        base_url: server.base_url.clone(),
        get_access_token: get_token,
        runner_version: "1.2.3".to_owned(),
        on_debug: Some(sink),
        on_auth_401: Some(Box::new(|_| true)),
        get_trusted_device_token: None,
    });

    let error = client.register_bridge_environment(&config()).unwrap_err();
    let fatal = error.fatal().expect("401 is fatal");
    assert_eq!(fatal.status, 401);
    assert_eq!(fatal.error_type.as_deref(), Some("environment_expired"));
    assert_eq!(
        fatal.message,
        format!(
            "Registration: Authentication failed (401): first failure. {BRIDGE_LOGIN_INSTRUCTION}"
        )
    );
    assert_eq!(server.request_count(), 2);
    assert!(messages_contain(
        &messages,
        "Registration: Retry after refresh also got 401"
    ));
}

#[test]
fn a_401_without_a_refresh_handler_is_fatal_after_one_request() {
    let server = MockServer::new(vec![MockResponse::json(
        401,
        r#"{"error":{"message":"nope","type":"environment_expired"}}"#,
    )]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    let error = client.register_bridge_environment(&config()).unwrap_err();
    assert_eq!(error.fatal_status(), Some(401));
    assert_eq!(server.request_count(), 1);
    assert!(messages_contain(
        &messages,
        "Registration: 401 received, no refresh handler"
    ));
}

#[test]
fn a_failed_refresh_returns_the_original_401() {
    let server = MockServer::new(vec![MockResponse::json(
        401,
        r#"{"error":{"message":"nope","type":"auth"}}"#,
    )]);
    let (messages, sink) = debug_sink();
    let client = BridgeApiClient::new(BridgeApiDeps {
        base_url: server.base_url.clone(),
        get_access_token: Box::new(|| Some("token".to_owned())),
        runner_version: "1.2.3".to_owned(),
        on_debug: Some(sink),
        on_auth_401: Some(Box::new(|_| false)),
        get_trusted_device_token: None,
    });

    let error = client.register_bridge_environment(&config()).unwrap_err();
    assert_eq!(error.fatal_status(), Some(401));
    assert_eq!(server.request_count(), 1);
    assert!(messages_contain(
        &messages,
        "Registration: Token refresh failed"
    ));
}

// ---------------------------------------------------------------------------
// Trusted-device token provider (`trustedDevice.ts` → `bridgeApi.ts:84-87`)
// ---------------------------------------------------------------------------

fn counting_gate(
    calls: Arc<AtomicUsize>,
    value: bool,
) -> impl Fn() -> bool + Send + Sync + 'static {
    move || {
        calls.fetch_add(1, Ordering::SeqCst);
        value
    }
}

fn counting_stored(
    calls: Arc<AtomicUsize>,
    token: &'static str,
) -> impl Fn() -> Option<String> + Send + Sync + 'static {
    move || {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(token.to_owned())
    }
}

fn counting_env(
    calls: Arc<AtomicUsize>,
    token: &'static str,
) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
    move |name: &str| {
        calls.fetch_add(1, Ordering::SeqCst);
        (name == crate::trusted_device::TRUSTED_DEVICE_TOKEN_ENV_VAR).then(|| token.to_owned())
    }
}

fn client_with_trusted_device<G, E, S>(
    base_url: &str,
    gate: G,
    env: E,
    stored: S,
) -> BridgeApiClient
where
    G: Fn() -> bool + Send + Sync + 'static,
    E: Fn(&str) -> Option<String> + Send + Sync + 'static,
    S: Fn() -> Option<String> + Send + Sync + 'static,
{
    let mut deps = BridgeApiDeps::new(base_url, "1.2.3", Box::new(|| Some("token-abc".to_owned())));
    deps.get_trusted_device_token = Some(trusted_device_token_provider(gate, env, stored));
    BridgeApiClient::new(deps)
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn trusted_device_provider_sends_the_env_token_and_skips_the_store() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"environment_id":"env_1","environment_secret":"secret_value"}"#,
    )]);
    let gate_calls = Arc::new(AtomicUsize::new(0));
    let env_calls = Arc::new(AtomicUsize::new(0));
    let stored_calls = Arc::new(AtomicUsize::new(0));
    let client = client_with_trusted_device(
        &server.base_url,
        counting_gate(Arc::clone(&gate_calls), true),
        counting_env(Arc::clone(&env_calls), "TD-TEST-R131-ENV"),
        counting_stored(Arc::clone(&stored_calls), "TD-TEST-R131-STORED"),
    );

    client.register_bridge_environment(&config()).unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("x-trusted-device-token"),
        Some("TD-TEST-R131-ENV"),
        "the env token wins and reaches the wire header"
    );
    assert_eq!(
        gate_calls.load(Ordering::SeqCst),
        1,
        "the provider asked the gate on this request"
    );
    assert_eq!(env_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        stored_calls.load(Ordering::SeqCst),
        0,
        "a truthy env token short-circuits the secure-store read"
    );
}

#[test]
fn trusted_device_provider_falls_back_to_the_stored_token_when_env_is_unset_or_empty() {
    let response = || {
        MockResponse::json(
            200,
            r#"{"environment_id":"env_1","environment_secret":"secret_value"}"#,
        )
    };
    let server = MockServer::new(vec![response(), response()]);
    let stored_calls = Arc::new(AtomicUsize::new(0));

    let unset_env = client_with_trusted_device(
        &server.base_url,
        || true,
        |_| None,
        counting_stored(Arc::clone(&stored_calls), "TD-TEST-R131-STORED"),
    );
    unset_env.register_bridge_environment(&config()).unwrap();

    // `trustedDevice.ts:48`'s `if (envToken)` is JS truthiness, so an
    // enterprise wrapper exporting the empty string does not shadow storage.
    let empty_env = client_with_trusted_device(
        &server.base_url,
        || true,
        |_| Some(String::new()),
        counting_stored(Arc::clone(&stored_calls), "TD-TEST-R131-STORED"),
    );
    empty_env.register_bridge_environment(&config()).unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            request.header("x-trusted-device-token"),
            Some("TD-TEST-R131-STORED")
        );
    }
    assert_eq!(stored_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn trusted_device_provider_gate_off_sends_no_header_and_reads_nothing() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"environment_id":"env_1","environment_secret":"secret_value"}"#,
    )]);
    let gate_calls = Arc::new(AtomicUsize::new(0));
    let env_calls = Arc::new(AtomicUsize::new(0));
    let stored_calls = Arc::new(AtomicUsize::new(0));
    let client = client_with_trusted_device(
        &server.base_url,
        counting_gate(Arc::clone(&gate_calls), false),
        counting_env(Arc::clone(&env_calls), "TD-TEST-R131-ENV"),
        counting_stored(Arc::clone(&stored_calls), "TD-TEST-R131-STORED"),
    );

    client.register_bridge_environment(&config()).unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "the request still goes out");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer token-abc")
    );
    assert_eq!(requests[0].header("x-trusted-device-token"), None);
    assert_eq!(gate_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        env_calls.load(Ordering::SeqCst),
        0,
        "gate off returns before the env read (`trustedDevice.ts:55-57`)"
    );
    assert_eq!(stored_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn trusted_device_provider_checks_the_gate_live_and_memoizes_the_token_lookup() {
    let gate_state = Arc::new(AtomicBool::new(false));
    let gate = {
        let state = Arc::clone(&gate_state);
        move || state.load(Ordering::SeqCst)
    };
    let stored_calls = Arc::new(AtomicUsize::new(0));
    let client = client_with_trusted_device(
        "http://127.0.0.1:9",
        gate,
        |_| None,
        counting_stored(Arc::clone(&stored_calls), "TD-TEST-R131-STORED"),
    );

    let headers = client.get_headers("token-abc");
    assert_eq!(header_value(&headers, "X-Trusted-Device-Token"), None);
    assert_eq!(
        stored_calls.load(Ordering::SeqCst),
        0,
        "gate off never reads the store"
    );

    gate_state.store(true, Ordering::SeqCst);
    let headers = client.get_headers("token-abc");
    assert_eq!(
        header_value(&headers, "X-Trusted-Device-Token"),
        Some("TD-TEST-R131-STORED")
    );
    assert_eq!(stored_calls.load(Ordering::SeqCst), 1);

    let _ = client.get_headers("token-abc");
    assert_eq!(
        stored_calls.load(Ordering::SeqCst),
        1,
        "`readStoredToken` is memoized (`trustedDevice.ts:45-52`)"
    );

    // The gate stays live: flipping it off suppresses the cached token without
    // dropping the cache, exactly like `:54-59`.
    gate_state.store(false, Ordering::SeqCst);
    let headers = client.get_headers("token-abc");
    assert_eq!(header_value(&headers, "X-Trusted-Device-Token"), None);
}

// ---------------------------------------------------------------------------
// Poll
// ---------------------------------------------------------------------------

#[test]
fn poll_returns_none_for_falsy_bodies_and_logs_the_first_empty_streak() {
    let server = MockServer::new(vec![
        MockResponse::json(200, ""),
        MockResponse::json(200, "null"),
        MockResponse::json(200, work_response()),
    ]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    assert!(
        client
            .poll_for_work("env_1", "secret", None, None)
            .unwrap()
            .is_none()
    );
    assert!(
        client
            .poll_for_work("env_1", "secret", None, None)
            .unwrap()
            .is_none()
    );
    let work = client
        .poll_for_work("env_1", "secret", None, None)
        .unwrap()
        .expect("third poll returns work");
    assert_eq!(work.id, "work_1");
    assert_eq!(work.kind, "work");
    assert_eq!(work.environment_id, "env_1");
    assert_eq!(work.state, "running");
    assert_eq!(work.data.kind, "session");
    assert_eq!(work.data.id, "sess_1");
    assert_eq!(work.secret, "payload");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/v1/environments/env_1/work/poll");
    assert_eq!(requests[0].header("authorization"), Some("Bearer secret"));
    assert_eq!(
        requests[0].header("anthropic-beta"),
        Some("environments-2025-11-01")
    );
    assert_eq!(requests[0].body, "");

    assert!(messages_contain(
        &messages,
        "GET .../work/poll -> 200 (no work, 1 consecutive empty polls)"
    ));
    let empty_logs = messages
        .lock()
        .unwrap()
        .iter()
        .filter(|message| message.contains("consecutive empty polls"))
        .count();
    assert_eq!(empty_logs, 1, "only streak 1 is logged, not streak 2");
    assert!(messages_contain(
        &messages,
        "GET .../work/poll -> 200 workId=work_1 type=session sessionId=sess_1"
    ));
}

#[test]
fn poll_logs_every_hundredth_consecutive_empty_poll() {
    let server = MockServer::new(vec![MockResponse::json(200, "")]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);
    // Seed the counter so the 100-interval branch is reachable with one poll.
    client.consecutive_empty_polls.store(99, Ordering::SeqCst);

    assert!(
        client
            .poll_for_work("env_1", "secret", None, None)
            .unwrap()
            .is_none()
    );
    assert!(messages_contain(
        &messages,
        "(no work, 100 consecutive empty polls)"
    ));
}

#[test]
fn poll_omits_the_session_suffix_when_the_work_data_id_is_empty() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"id":"work_2","type":"work","environment_id":"env_1","state":"queued","data":{"type":"healthcheck","id":""},"secret":"payload","created_at":"2026-01-01T00:00:00Z"}"#,
    )]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    let work = client
        .poll_for_work("env_1", "secret", None, None)
        .unwrap()
        .expect("work");
    assert_eq!(work.data.kind, "healthcheck");
    assert!(messages_contain(
        &messages,
        "GET .../work/poll -> 200 workId=work_2 type=healthcheck"
    ));
    assert!(
        !messages
            .lock()
            .unwrap()
            .iter()
            .any(|message| message.contains("sessionId=")),
        "an empty data.id must not produce a sessionId suffix"
    );
}

#[test]
fn poll_appends_the_reclaim_parameter_only_when_supplied() {
    let server = MockServer::new(vec![
        MockResponse::json(200, ""),
        MockResponse::json(200, ""),
    ]);
    let client = client_with_token(&server.base_url, Some("token"));
    client
        .poll_for_work("env_1", "secret", None, Some(5000))
        .unwrap();
    client.poll_for_work("env_1", "secret", None, None).unwrap();

    let requests = server.requests();
    assert_eq!(
        requests[0].path,
        "/v1/environments/env_1/work/poll?reclaim_older_than_ms=5000"
    );
    assert_eq!(requests[1].path, "/v1/environments/env_1/work/poll");
}

#[test]
fn poll_rejects_an_unsafe_environment_id_before_any_request() {
    let server = MockServer::new(vec![]);
    let client = client_with_token(&server.base_url, Some("token"));

    let error = client
        .poll_for_work("../admin", "secret", None, None)
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Invalid environmentId: contains unsafe characters"
    );
    assert_eq!(server.request_count(), 0);
}

#[test]
fn poll_cancellation_returns_the_axios_cancel_shape_promptly() {
    let server = MockServer::new(vec![MockResponse::delayed(
        200,
        "{}",
        Duration::from_secs(3),
    )]);
    let client = client_with_token(&server.base_url, Some("token"));
    let cancel = CancelHandle::new();
    let canceller = {
        let cancel = cancel.clone();
        let requests = Arc::clone(&server.requests);
        thread::spawn(move || {
            // Wait for the server to ACTUALLY have the request, rather than for a
            // fixed 120 ms. The assertion below (`request_count() == 1`) is the
            // property under test, and a sleep made it a race: under full-suite
            // load a descheduled request thread had not opened the connection yet,
            // the cancel landed first, and the abort surfaced before the server saw
            // anything. Measured in round 100's gate — failed once in the suite,
            // ok three times alone. 5 s is a bound, not an expectation.
            let deadline = Instant::now() + Duration::from_secs(5);
            while requests.lock().unwrap().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            cancel.cancel();
        })
    };

    let started = Instant::now();
    let error = client
        .poll_for_work("env_1", "secret", Some(&cancel), None)
        .unwrap_err();
    let elapsed = started.elapsed();
    canceller.join().unwrap();

    assert!(error.is_canceled());
    assert_eq!(error.code(), Some(ERR_CANCELED));
    assert_eq!(error.message(), "canceled");
    assert!(
        elapsed < Duration::from_secs(1),
        "cancellation waited for the socket ({elapsed:?})"
    );
    assert_eq!(
        server.request_count(),
        1,
        "the request had reached the server"
    );
}

#[test]
fn an_already_cancelled_poll_never_reaches_the_server() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let client = client_with_token(&server.base_url, Some("token"));
    let cancel = CancelHandle::new();
    cancel.cancel();

    let error = client
        .poll_for_work("env_1", "secret", Some(&cancel), None)
        .unwrap_err();
    assert!(error.is_canceled());
    assert_eq!(server.request_count(), 0);
}

#[test]
fn js_falsy_matches_javascript_truthiness() {
    for value in [
        Value::Null,
        Value::Bool(false),
        Value::from(0),
        Value::String(String::new()),
    ] {
        assert!(js_falsy(&value), "{value} is falsy in JavaScript");
    }
    for value in [
        Value::Bool(true),
        Value::from(1),
        Value::String("x".to_owned()),
        serde_json::json!({}),
        serde_json::json!([]),
    ] {
        assert!(!js_falsy(&value), "{value} is truthy in JavaScript");
    }
}

// ---------------------------------------------------------------------------
// Work-item endpoints
// ---------------------------------------------------------------------------

#[test]
fn acknowledge_posts_an_empty_object_with_the_session_token() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("oauth-token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    client
        .acknowledge_work("env_1", "work_1", "session-token")
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/environments/env_1/work/work_1/ack");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer session-token"),
        "ack authenticates with the session ingress token"
    );
    assert_eq!(requests[0].body, "{}");
    assert!(messages_contain(
        &messages,
        "[bridge:api] POST .../work/work_1/ack"
    ));
    assert!(messages_contain(
        &messages,
        "[bridge:api] POST .../work/work_1/ack -> 200"
    ));
}

#[test]
fn stop_posts_the_force_flag_with_the_oauth_token() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let client = client_with_token(&server.base_url, Some("oauth-token"));

    client.stop_work("env_1", "work_1", true).unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/environments/env_1/work/work_1/stop");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer oauth-token")
    );
    assert_eq!(requests[0].body, "{\"force\":true}");
}

#[test]
fn deregister_is_a_delete_with_no_body_using_the_oauth_token() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let client = client_with_token(&server.base_url, Some("oauth-token"));

    client.deregister_environment("env_1").unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/v1/environments/bridge/env_1");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer oauth-token")
    );
    assert_eq!(requests[0].body, "");
}

#[test]
fn archive_treats_409_as_already_archived() {
    let server = MockServer::new(vec![MockResponse::json(
        409,
        r#"{"error":{"message":"already archived"}}"#,
    )]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    client.archive_session("sess_1").unwrap();

    assert_eq!(server.requests()[0].path, "/v1/sessions/sess_1/archive");
    assert_eq!(server.requests()[0].body, "{}");
    assert!(messages_contain(
        &messages,
        "POST /v1/sessions/sess_1/archive -> 409 (already archived)"
    ));
}

#[test]
fn archive_propagates_a_fatal_404() {
    let server = MockServer::new(vec![MockResponse::json(
        404,
        r#"{"error":{"message":"no such session"}}"#,
    )]);
    let client = client_with_token(&server.base_url, Some("token"));

    let error = client.archive_session("sess_1").unwrap_err();
    let fatal = error.fatal().expect("404 is fatal");
    assert_eq!(fatal.status, 404);
    assert_eq!(fatal.message, "no such session");
}

#[test]
fn reconnect_posts_the_session_id() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let client = client_with_token(&server.base_url, Some("token"));

    client.reconnect_session("env_1", "sess_1").unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/environments/env_1/bridge/reconnect");
    assert_eq!(requests[0].body, "{\"session_id\":\"sess_1\"}");
}

#[test]
fn heartbeat_returns_the_lease_status_and_accepts_the_extra_server_fields() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"lease_extended":false,"state":"active","last_heartbeat":"2026-01-01T00:00:00Z","ttl_seconds":300}"#,
    )]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("oauth-token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);

    let heartbeat = client
        .heartbeat_work("env_1", "work_1", "session-token")
        .unwrap();
    assert_eq!(
        heartbeat,
        WorkHeartbeat {
            lease_extended: false,
            state: "active".to_owned()
        }
    );

    let requests = server.requests();
    assert_eq!(
        requests[0].path,
        "/v1/environments/env_1/work/work_1/heartbeat"
    );
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer session-token")
    );
    assert_eq!(requests[0].body, "{}");
    assert!(messages_contain(
        &messages,
        "POST .../work/work_1/heartbeat -> 200 lease_extended=false state=active"
    ));
}

#[test]
fn permission_response_events_are_wrapped_in_an_events_array() {
    let server = MockServer::new(vec![MockResponse::json(200, "{}")]);
    let (messages, sink) = debug_sink();
    let mut deps = BridgeApiDeps::new(
        &server.base_url,
        "1.2.3",
        Box::new(|| Some("oauth-token".to_owned())),
    );
    deps.on_debug = Some(sink);
    let client = BridgeApiClient::new(deps);
    let event = PermissionResponseEvent::success(
        "req_1",
        serde_json::json!({"behavior":"allow","updatedInput":{}}),
    );

    client
        .send_permission_response_event("sess_1", &event, "session-token")
        .unwrap();

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/sessions/sess_1/events");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer session-token")
    );
    assert_eq!(
        requests[0].body,
        "{\"events\":[{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"req_1\",\"response\":{\"behavior\":\"allow\",\"updatedInput\":{}}}}]}"
    );
    assert!(messages_contain(
        &messages,
        "POST /v1/sessions/sess_1/events type=control_response"
    ));
    assert!(messages_contain(
        &messages,
        "[bridge:api] >>> {\"events\":["
    ));
}

#[test]
fn a_work_id_with_path_characters_is_rejected_before_any_request() {
    let server = MockServer::new(vec![]);
    let client = client_with_token(&server.base_url, Some("token"));

    let error = client
        .acknowledge_work("env_1", "../work", "session-token")
        .unwrap_err();
    assert_eq!(
        error.message(),
        "Invalid workId: contains unsafe characters"
    );
    assert_eq!(server.request_count(), 0);
}

// ---------------------------------------------------------------------------
// Status mapping
// ---------------------------------------------------------------------------

#[test]
fn handle_error_status_maps_every_legacy_branch() {
    let success_note = |message: String| format!("{message}. {BRIDGE_LOGIN_INSTRUCTION}");

    assert!(handle_error_status(200, &serde_json::json!({}), "Ctx").is_ok());
    assert!(handle_error_status(204, &Value::Null, "Ctx").is_ok());

    let error = handle_error_status(
        401,
        &serde_json::json!({"error":{"message":"why","type":"environment_expired"}}),
        "Ctx",
    )
    .unwrap_err();
    let fatal = error.fatal().unwrap();
    assert_eq!(fatal.status, 401);
    assert_eq!(fatal.error_type.as_deref(), Some("environment_expired"));
    assert_eq!(
        fatal.message,
        success_note("Ctx: Authentication failed (401): why".to_owned())
    );

    let error = handle_error_status(401, &Value::Null, "Ctx").unwrap_err();
    assert_eq!(
        error.message(),
        format!("Ctx: Authentication failed (401). {BRIDGE_LOGIN_INSTRUCTION}")
    );

    // The 401/403/default suffix is a truthiness test: an empty server message
    // adds no `: ` (`bridgeApi.ts:467`), while 404 keeps the empty string
    // because it uses `??`.
    let error = handle_error_status(401, &serde_json::json!({"message":""}), "Ctx").unwrap_err();
    assert_eq!(
        error.message(),
        format!("Ctx: Authentication failed (401). {BRIDGE_LOGIN_INSTRUCTION}")
    );
    let error = handle_error_status(404, &serde_json::json!({"message":""}), "Ctx").unwrap_err();
    assert_eq!(error.message(), "");

    // A 403 whose error type says the session expired gets the clean status
    // text, not the permissions sentence (`bridgeApi.ts:471-478`).
    let error = handle_error_status(
        403,
        &serde_json::json!({"error":{"type":"session_expired"}}),
        "Ctx",
    )
    .unwrap_err();
    assert_eq!(error.fatal_status(), Some(403));
    assert_eq!(
        error.message(),
        "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control."
    );

    let error = handle_error_status(
        403,
        &serde_json::json!({"error":{"type":"lifetime_exceeded","message":"denied"}}),
        "Ctx",
    )
    .unwrap_err();
    assert_eq!(
        error.message(),
        "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control."
    );

    let error =
        handle_error_status(403, &serde_json::json!({"message":"denied"}), "Ctx").unwrap_err();
    assert_eq!(
        error.message(),
        "Ctx: Access denied (403): denied. Check your organization permissions."
    );

    let error = handle_error_status(404, &serde_json::json!({"error":{"message":"gone"}}), "Ctx")
        .unwrap_err();
    assert_eq!(error.message(), "gone");

    let error = handle_error_status(404, &Value::Null, "Ctx").unwrap_err();
    assert_eq!(
        error.message(),
        "Ctx: Not found (404). Remote Control may not be available for this organization."
    );

    let error = handle_error_status(410, &Value::Null, "Ctx").unwrap_err();
    let fatal = error.fatal().unwrap();
    assert_eq!(fatal.status, 410);
    assert_eq!(
        fatal.error_type.as_deref(),
        Some("environment_expired"),
        "410 defaults the error type"
    );
    assert_eq!(
        fatal.message,
        "Remote Control session has expired. Please restart with `claude remote-control` or /remote-control."
    );

    let error = handle_error_status(410, &Value::Null, "Ctx").unwrap_err();
    assert_eq!(error.code(), None, "fatal errors carry no axios code");

    let error = handle_error_status(429, &Value::Null, "Ctx").unwrap_err();
    assert_eq!(
        error.message(),
        "Ctx: Rate limited (429). Polling too frequently."
    );
    assert!(error.fatal().is_none());

    // Only 200 and 204 are success statuses in the legacy switch; a 201 falls
    // into the default branch.
    let error = handle_error_status(201, &Value::Null, "Ctx").unwrap_err();
    assert_eq!(error.message(), "Ctx: Failed with status 201");

    let error = handle_error_status(400, &serde_json::json!({"message":"bad"}), "Ctx").unwrap_err();
    assert_eq!(error.message(), "Ctx: Failed with status 400: bad");
}

#[test]
fn expired_error_type_matches_the_two_substrings_case_sensitively() {
    assert!(is_expired_error_type(Some("environment_expired")));
    assert!(is_expired_error_type(Some("session_lifetime_exceeded")));
    assert!(!is_expired_error_type(Some("Expired")));
    assert!(!is_expired_error_type(Some("auth")));
    assert!(!is_expired_error_type(None));
}

#[test]
fn suppressible_403_requires_status_403_and_a_scope_mention() {
    let fatal = |status: u16, message: &str| BridgeFatalError {
        message: message.to_owned(),
        status,
        error_type: None,
    };
    assert!(is_suppressible_403(&fatal(
        403,
        "Ctx: Access denied (403): missing external_poll_sessions"
    )));
    assert!(is_suppressible_403(&fatal(
        403,
        "Ctx: Access denied (403): needs environments:manage"
    )));
    assert!(!is_suppressible_403(&fatal(
        403,
        "Ctx: Access denied (403): needs another scope"
    )));
    assert!(!is_suppressible_403(&fatal(
        401,
        "Ctx: missing external_poll_sessions"
    )));
}

#[test]
fn transport_timeouts_and_5xx_use_the_axios_code_and_message() {
    let slow = MockServer::new(vec![MockResponse::delayed(
        200,
        "{}",
        Duration::from_millis(600),
    )]);
    let error = execute_inner(
        reqwest::Method::GET,
        format!("{}/slow", slow.base_url),
        Vec::new(),
        None,
        Duration::from_millis(120),
    )
    .unwrap_err();
    assert_eq!(error.code(), Some(ECONNABORTED));
    assert_eq!(error.message(), "timeout of 120ms exceeded");

    let failing = MockServer::new(vec![MockResponse::json(
        500,
        r#"{"error":{"message":"boom"}}"#,
    )]);
    let error = execute_inner(
        reqwest::Method::GET,
        format!("{}/fail", failing.base_url),
        Vec::new(),
        None,
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert_eq!(error.code(), Some(ERR_BAD_RESPONSE));
    assert_eq!(error.message(), "Request failed with status code 500");
}

#[test]
fn socket_error_kinds_map_to_the_axios_codes_the_retry_loop_uses() {
    // A dead loopback port cannot exercise ECONNREFUSED on this host (measured
    // 2026-11-04: the connect times out instead of being refused), so the
    // mapping itself is asserted at the seam reqwest feeds.
    assert_eq!(
        code_for_io_kind(std::io::ErrorKind::ConnectionRefused),
        Some(ECONNREFUSED)
    );
    assert_eq!(
        code_for_io_kind(std::io::ErrorKind::ConnectionReset),
        Some(ECONNRESET)
    );
    assert_eq!(
        code_for_io_kind(std::io::ErrorKind::HostUnreachable),
        Some(EHOSTUNREACH)
    );
    assert_eq!(
        code_for_io_kind(std::io::ErrorKind::NetworkUnreachable),
        Some(ENETUNREACH)
    );
    assert_eq!(
        code_for_io_kind(std::io::ErrorKind::TimedOut),
        Some(ETIMEDOUT)
    );
    assert_eq!(code_for_io_kind(std::io::ErrorKind::Other), None);
}

// ---------------------------------------------------------------------------
// Debug helpers
// ---------------------------------------------------------------------------

#[test]
fn validate_bridge_id_matches_the_legacy_allowlist() {
    for valid in ["abc", "cse_123-x", "A0_-"] {
        assert_eq!(validate_bridge_id(valid, "label").unwrap(), valid);
    }
    for invalid in ["", "a b", "a.b", "a/b", "a\n", "../admin"] {
        let error = validate_bridge_id(invalid, "environmentId").unwrap_err();
        assert_eq!(
            error.message(),
            "Invalid environmentId: contains unsafe characters",
            "input {invalid:?}"
        );
    }
}

#[test]
fn redaction_matches_the_legacy_probe_output() {
    // Captured from `bun -e` running the real `redactSecrets` in the main
    // checkout: long values keep 8 leading and 4 trailing characters; short
    // values become [REDACTED].
    let input = r#"{"environment_secret":"abcdefghijklmnopqrstuvwxyz","token":"short","secret":"0123456789abcdef","other":1,"session_ingress_token":"0123456789abcdefZ"}"#;
    assert_eq!(
        redact_secrets(input),
        r#"{"environment_secret":"abcdefgh...wxyz","token":"[REDACTED]","secret":"01234567...cdef","other":1,"session_ingress_token":"01234567...defZ"}"#
    );
}

#[test]
fn debug_truncate_collapses_newlines_and_reports_the_flat_length() {
    assert_eq!(debug_truncate("a\nb"), "a\\nb");
    let long = "x".repeat(2005);
    let truncated = debug_truncate(&long);
    assert_eq!(truncated.len(), 2000 + "... (2005 chars)".len());
    assert!(truncated.ends_with("... (2005 chars)"));
}

#[test]
fn extract_error_detail_prefers_the_top_level_message() {
    assert_eq!(
        extract_error_detail(&serde_json::json!({"message":"m","error":{"message":"e"}})),
        Some("m".to_owned())
    );
    assert_eq!(
        extract_error_detail(&serde_json::json!({"error":{"message":"e"}})),
        Some("e".to_owned())
    );
    assert_eq!(
        extract_error_detail(&serde_json::json!({"message":""})),
        Some(String::new()),
        "an empty string message is still the detail (nullish, not falsy)"
    );
    assert_eq!(extract_error_detail(&Value::Null), None);
    assert_eq!(
        extract_error_detail(&serde_json::json!({"message":5,"error":{"message":"e"}})),
        Some("e".to_owned()),
        "a non-string message falls through to error.message"
    );
}

// ---------------------------------------------------------------------------
// Code-session API
// ---------------------------------------------------------------------------

#[test]
fn create_code_session_posts_the_bridge_positive_signal_and_tags() {
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"session":{"id":"cse_abc"}}"#,
    )]);
    let tags = vec!["tag_a".to_owned(), "tag_b".to_owned()];

    let session = create_code_session(
        &server.base_url,
        "access-token",
        "My title",
        5000,
        Some(&tags),
    )
    .expect("session id");

    assert_eq!(session, "cse_abc");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/code/sessions");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer access-token")
    );
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(
        requests[0].header("accept"),
        Some("application/json, text/plain, */*")
    );
    assert_eq!(requests[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        requests[0].header("anthropic-beta"),
        None,
        "the SDK-facing wrappers send no beta header"
    );
    assert_eq!(requests[0].header("x-environment-runner-version"), None);
    assert_eq!(
        requests[0].body,
        r#"{"title":"My title","bridge":{},"tags":["tag_a","tag_b"]}"#
    );
}

#[test]
fn create_code_session_accepts_201_and_omits_empty_tags() {
    let server = MockServer::new(vec![MockResponse::json(
        201,
        r#"{"session":{"id":"cse_created"}}"#,
    )]);
    let empty: Vec<String> = Vec::new();

    assert_eq!(
        create_code_session(&server.base_url, "token", "T", 1000, Some(&empty)),
        Some("cse_created".to_owned())
    );
    assert_eq!(server.requests()[0].body, r#"{"title":"T","bridge":{}}"#);
}

#[test]
fn create_code_session_returns_none_and_logs_every_failure_shape() {
    // Non-cse id.
    let server = MockServer::new(vec![MockResponse::json(
        200,
        r#"{"session":{"id":"sess_other"}}"#,
    )]);
    let (session, messages) = capture_code_session_log(|| {
        create_code_session(&server.base_url, "token", "T", 1000, None)
    });
    assert_eq!(session, None);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("[code-session] No session.id (cse_*) in response:")),
        "{messages:?}"
    );

    // Non-200/201 with a server detail.
    let server = MockServer::new(vec![MockResponse::json(
        400,
        r#"{"error":{"message":"bad title"}}"#,
    )]);
    let (session, messages) = capture_code_session_log(|| {
        create_code_session(&server.base_url, "token", "T", 1000, None)
    });
    assert_eq!(session, None);
    assert!(
        messages
            .iter()
            .any(|message| message == "[code-session] Session create failed 400: bad title"),
        "{messages:?}"
    );

    // Transport failure. `dead_base_url` binds-then-drops an ephemeral port,
    // which is a race under load: another test can take that freed port before
    // this request connects, and then `create_code_session` reaches a LIVE
    // listener and the logged message is something other than the transport
    // failure this arm is about. Re-probe until the refusal is real — the same
    // containment-safe retry `policy_limits` uses — then assert the arm.
    let mut logged = None;
    for _ in 0..32 {
        let base_url = dead_base_url();
        let (session, messages) =
            capture_code_session_log(|| create_code_session(&base_url, "token", "T", 1000, None));
        if session.is_none()
            && messages
                .iter()
                .any(|message| message.starts_with("[code-session] Session create request failed:"))
        {
            logged = Some((session, messages));
            break;
        }
        // Port taken by another test: this is the harness, not the code under
        // test, so try another freed port.
    }
    let (session, messages) = logged.expect("thirty-two freed ports all taken is not credible");
    assert_eq!(session, None);
    assert!(
        messages
            .iter()
            .any(|message| message.starts_with("[code-session] Session create request failed:")),
        "{messages:?}"
    );
}

#[test]
fn fetch_remote_credentials_accepts_string_and_numeric_worker_epochs() {
    let server = MockServer::new(vec![
        MockResponse::json(
            200,
            r#"{"worker_jwt":"jwt","api_base_url":"https://api.example","expires_in":3600,"worker_epoch":"42"}"#,
        ),
        MockResponse::json(
            200,
            r#"{"worker_jwt":"jwt2","api_base_url":"https://api2.example","expires_in":60,"worker_epoch":7}"#,
        ),
    ]);

    let first = fetch_remote_credentials(
        "cse_1",
        &server.base_url,
        "token",
        1000,
        Some("device-token"),
    )
    .expect("string epoch");
    assert_eq!(
        first,
        RemoteCredentials {
            worker_jwt: "jwt".to_owned(),
            api_base_url: "https://api.example".to_owned(),
            expires_in: 3600.0,
            worker_epoch: 42,
        }
    );

    let second = fetch_remote_credentials("cse_1", &server.base_url, "token", 1000, None)
        .expect("number epoch");
    assert_eq!(second.worker_epoch, 7);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/code/sessions/cse_1/bridge");
    assert_eq!(requests[0].body, "{}");
    assert_eq!(
        requests[0].header("x-trusted-device-token"),
        Some("device-token")
    );
    assert_eq!(
        requests[1].header("x-trusted-device-token"),
        None,
        "an absent trusted-device token omits the header"
    );
}

#[test]
fn register_worker_posts_and_returns_the_epoch() {
    let server = MockServer::new(vec![
        MockResponse::json(200, r#"{"worker_epoch":"42"}"#),
        MockResponse::json(200, r#"{"worker_epoch":7}"#),
        MockResponse::json(200, r#"{"worker_epoch":"not-a-number"}"#),
        MockResponse::json(404, r#"{"error":{"message":"no such session"}}"#),
    ]);
    let session_url = format!("{}/v1/code/sessions/cse_1", server.base_url);
    assert_eq!(register_worker(&session_url, "tok").unwrap(), 42);
    assert_eq!(register_worker(&session_url, "tok").unwrap(), 7);
    assert!(register_worker(&session_url, "tok").is_err());
    let error = register_worker(&session_url, "tok").unwrap_err();
    assert!(error.contains("registerWorker failed 404"), "{error}");
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[0].path,
        "/v1/code/sessions/cse_1/worker/register"
    );
    assert_eq!(requests[0].body, "{}");
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer tok")
    );
    assert_eq!(
        requests[0].header("anthropic-version"),
        Some("2023-06-01")
    );
}

#[test]
fn fetch_remote_credentials_returns_none_for_every_malformed_shape() {
    let cases: Vec<(&str, &str)> = vec![
        (
            r#"{"worker_jwt":"jwt","expires_in":3600,"worker_epoch":1}"#,
            "malformed",
        ),
        (
            r#"{"worker_jwt":"jwt","api_base_url":"u","expires_in":"3600","worker_epoch":1}"#,
            "malformed",
        ),
        (
            r#"{"worker_jwt":"jwt","api_base_url":"u","expires_in":3600}"#,
            "malformed",
        ),
        (
            r#"{"worker_jwt":"jwt","api_base_url":"u","expires_in":3600,"worker_epoch":"abc"}"#,
            "worker_epoch invalid",
        ),
        (
            r#"{"worker_jwt":"jwt","api_base_url":"u","expires_in":3600,"worker_epoch":9007199254740992}"#,
            "worker_epoch invalid",
        ),
        (
            r#"{"worker_jwt":"jwt","api_base_url":"u","expires_in":3600,"worker_epoch":true}"#,
            "worker_epoch invalid",
        ),
    ];

    for (body, expected_log) in cases {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let server = MockServer::new(vec![MockResponse::json(200, body)]);
        let captured = Arc::clone(&messages);
        let sink: std::rc::Rc<dyn Fn(&str)> = std::rc::Rc::new(move |message: &str| {
            captured.lock().unwrap().push(message.to_owned())
        });
        let credentials = with_code_session_debug_sink(sink, || {
            fetch_remote_credentials("cse_1", &server.base_url, "token", 1000, None)
        });
        assert_eq!(credentials, None, "body {body}");
        assert!(
            messages_contain(&messages, expected_log),
            "body {body} should log {expected_log:?}, got {:?}",
            messages.lock().unwrap()
        );
    }
}

#[test]
fn fetch_remote_credentials_maps_http_failures_to_none_with_the_legacy_logs() {
    let messages = Arc::new(Mutex::new(Vec::new()));

    // 404 is a response under `validateStatus < 500`; the detail is logged.
    let server = MockServer::new(vec![MockResponse::json(
        404,
        r#"{"error":{"message":"gone"}}"#,
    )]);
    let captured = Arc::clone(&messages);
    let sink: std::rc::Rc<dyn Fn(&str)> =
        std::rc::Rc::new(move |message: &str| captured.lock().unwrap().push(message.to_owned()));
    let credentials = with_code_session_debug_sink(sink, || {
        fetch_remote_credentials("cse_1", &server.base_url, "token", 1000, None)
    });
    assert_eq!(credentials, None);
    assert!(messages_contain(
        &messages,
        "[code-session] /bridge failed 404: gone"
    ));

    // 500 is a transport rejection (validateStatus < 500 is false), so the
    // request-failed branch logs instead of the detail branch.
    let messages = Arc::new(Mutex::new(Vec::new()));
    let server = MockServer::new(vec![MockResponse::json(
        500,
        r#"{"error":{"message":"boom"}}"#,
    )]);
    let captured = Arc::clone(&messages);
    let sink: std::rc::Rc<dyn Fn(&str)> =
        std::rc::Rc::new(move |message: &str| captured.lock().unwrap().push(message.to_owned()));
    let credentials = with_code_session_debug_sink(sink, || {
        fetch_remote_credentials("cse_1", &server.base_url, "token", 1000, None)
    });
    assert_eq!(credentials, None);
    assert!(messages_contain(
        &messages,
        "[code-session] /bridge request failed: Request failed with status code 500"
    ));
}

#[test]
fn js_number_matches_the_probed_javascript_semantics() {
    // Values captured from the main checkout: `Number(raw)`.
    let cases = [
        ("", 0.0),
        ("  ", 0.0),
        ("0x10", 16.0),
        ("1e3", 1000.0),
        (" 5 ", 5.0),
        (".5", 0.5),
        ("5.", 5.0),
        ("0b101", 5.0),
        ("0o17", 15.0),
    ];
    for (raw, expected) in cases {
        assert_eq!(js_number(raw), expected, "Number({raw:?})");
    }
    assert!(js_number("inf").is_nan());
    assert!(js_number("abc").is_nan());
    assert!(js_number("1_0").is_nan());
    assert!(js_number("+0x10").is_nan());
    assert!(js_number("1e").is_nan());
    assert_eq!(js_number("Infinity"), f64::INFINITY);
    assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
}

#[test]
fn safe_integer_matches_number_issafeinteger() {
    assert!(is_safe_integer(42.0));
    assert!(is_safe_integer(9_007_199_254_740_991.0));
    assert!(!is_safe_integer(9_007_199_254_740_992.0));
    assert!(!is_safe_integer(42.5));
    assert!(!is_safe_integer(f64::INFINITY));
    assert!(!is_safe_integer(f64::NAN));
}

#[test]
fn cancel_handle_is_shared_between_clones() {
    let handle = CancelHandle::new();
    let clone = handle.clone();
    assert!(!clone.is_cancelled());
    handle.cancel();
    assert!(clone.is_cancelled());
}
