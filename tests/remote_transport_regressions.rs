use super::*;

#[path = "../rust/mtls.rs"]
mod mtls;

use std::io::Write as _;
use std::net::TcpListener;
use std::sync::mpsc;

use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

fn assert_plaintext_error(error: &str, secure_scheme: &str) {
    assert!(error.contains("non-loopback"), "{error}");
    assert!(
        error.contains(&format!("use {secure_scheme}://")),
        "{error}"
    );
    assert!(error.contains("loopback development"), "{error}");
}

#[test]
fn non_loopback_plaintext_transport_plans_are_rejected() {
    let flags = [
        TransportFlags::default(),
        TransportFlags {
            post_for_session_ingress_v2: true,
            ..TransportFlags::default()
        },
        TransportFlags {
            use_ccr_v2: true,
            ..TransportFlags::default()
        },
    ];
    for flag in &flags {
        let error =
            select_transport_for_url("ws://synthetic.invalid/session?token=synthetic-query", flag)
                .unwrap_err();
        assert_plaintext_error(&error, "wss");
        assert!(!error.contains("synthetic-query"), "{error}");
    }

    let error = select_transport_for_url(
        "http://synthetic.invalid/session?token=synthetic-query",
        &TransportFlags {
            use_ccr_v2: true,
            ..TransportFlags::default()
        },
    )
    .unwrap_err();
    assert_plaintext_error(&error, "https");
    assert!(!error.contains("synthetic-query"), "{error}");
}

#[test]
fn loopback_and_tls_transport_plans_remain_available() {
    for url in [
        "ws://localhost:32123/session",
        "ws://127.0.0.1:32123/session",
        "ws://[::1]:32123/session",
        "wss://synthetic.invalid/session",
    ] {
        let plan = select_transport_for_url(url, &TransportFlags::default()).unwrap();
        assert!(matches!(plan, TransportPlan::WebSocket { .. }), "{url}");
    }
    for url in [
        "http://localhost:32123/session",
        "http://127.0.0.1:32123/session",
        "http://[::1]:32123/session",
        "https://synthetic.invalid/session",
    ] {
        let plan = select_transport_for_url(
            url,
            &TransportFlags {
                use_ccr_v2: true,
                ..TransportFlags::default()
            },
        )
        .unwrap();
        assert!(matches!(plan, TransportPlan::Sse { .. }), "{url}");
    }
}

#[test]
fn direct_websocket_rejects_plaintext_remote_before_connecting() {
    let mut conn = WsConnection::new(
        "ws://synthetic.invalid/session".to_owned(),
        session_ingress_auth_headers(Some("synthetic-token"), None),
        None,
        WsTimings::default(),
        true,
    );
    let error = conn.connect().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_plaintext_error(&error.to_string(), "wss");
    assert_eq!(conn.state(), WsState::Idle);

    let error = ws_connect("ws://synthetic.invalid/session", &[]).unwrap_err();
    assert_plaintext_error(&error, "wss");
}

#[test]
fn direct_sse_rejects_plaintext_remote_reads_and_writes() {
    let auth: HeaderSource =
        Arc::new(|| session_ingress_auth_headers(Some("synthetic-token"), None));
    let mut transport = SseTransport::new(
        SseConfig {
            url: "http://synthetic.invalid/worker/events/stream".to_owned(),
            ..SseConfig::default()
        },
        auth,
        None,
    );
    let error = transport.connect().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_plaintext_error(&error.to_string(), "https");
    assert_eq!(transport.state(), SseState::Idle);
    assert_eq!(
        transport.write_message(&json!({"type": "synthetic-session-event"})),
        PostOutcome::InsecureRemoteUrl
    );
    let error = transport
        .write_line("{\"type\":\"synthetic-session-event\"}")
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_plaintext_error(&error.to_string(), "https");
}

#[test]
fn direct_hybrid_rejects_plaintext_remote_reads_and_writes() {
    let token: TokenSource = Arc::new(|| Some("synthetic-token".to_owned()));
    let mut transport = HybridTransport::new(
        "ws://synthetic.invalid/ws/session".to_owned(),
        session_ingress_auth_headers(Some("synthetic-token"), None),
        None,
        token,
        HybridOptions::default(),
    );
    let error = transport.connect().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_plaintext_error(&error.to_string(), "wss");
    for error in [
        transport
            .write_message(json!({"type": "synthetic-session-event"}))
            .unwrap_err(),
        transport
            .write_batch(vec![json!({"type": "synthetic-session-event"})])
            .unwrap_err(),
        transport.flush().unwrap_err(),
    ] {
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_plaintext_error(&error.to_string(), "https");
    }
}

#[test]
fn loopback_websocket_still_sends_synthetic_auth_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (seen_tx, seen_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut socket = tungstenite::accept_hdr(
            stream,
            |request: &tungstenite::handshake::server::Request,
             response: tungstenite::handshake::server::Response| {
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned)
                };
                seen_tx
                    .send((header("Authorization"), header("Cookie")))
                    .unwrap();
                Ok(response)
            },
        )
        .unwrap();
        socket
            .close(Some(CloseFrame {
                code: CloseCode::from(1000),
                reason: "synthetic-test-complete".into(),
            }))
            .unwrap();
    });

    let mut conn = WsConnection::new(
        format!("ws://{address}/session"),
        vec![
            (
                "Authorization".to_owned(),
                "Bearer synthetic-token".to_owned(),
            ),
            (
                "Cookie".to_owned(),
                "sessionKey=synthetic-session".to_owned(),
            ),
        ],
        None,
        WsTimings {
            base_ms: 1,
            max_ms: 2,
            give_up_ms: 100,
            jitter: false,
            poll_ms: 5,
        },
        false,
    );
    conn.connect().unwrap();
    let seen = seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while conn.state() != WsState::Closed && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let closed = conn.state() == WsState::Closed;
    conn.close().unwrap();
    if let Some(handle) = conn.thread.take() {
        handle.join().unwrap();
    }
    server.join().unwrap();

    assert_eq!(seen.0.as_deref(), Some("Bearer synthetic-token"));
    assert_eq!(seen.1.as_deref(), Some("sessionKey=synthetic-session"));
    assert!(
        closed,
        "loopback WebSocket did not finish its close handshake"
    );
}

struct Synthetic4003Server {
    address: std::net::SocketAddr,
    seen: mpsc::Receiver<Option<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Synthetic4003Server {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (seen_tx, seen_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut connections = 0;
            while !server_stop.load(Ordering::SeqCst)
                && Instant::now() < deadline
                && connections < 4
            {
                let (stream, _) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut socket = tungstenite::accept_hdr(
                    stream,
                    |request: &tungstenite::handshake::server::Request,
                     response: tungstenite::handshake::server::Response| {
                        let authorization = request
                            .headers()
                            .get("Authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned);
                        seen_tx.send(authorization).unwrap();
                        Ok(response)
                    },
                )
                .unwrap();
                socket
                    .close(Some(CloseFrame {
                        code: CloseCode::from(4003),
                        reason: "synthetic-auth-close".into(),
                    }))
                    .unwrap();
                connections += 1;
            }
        });
        Self {
            address,
            seen: seen_rx,
            stop,
            thread: Some(handle),
        }
    }

    fn finish(mut self) -> Vec<Option<String>> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            handle.join().unwrap();
        }
        self.seen.try_iter().collect()
    }
}

fn exercise_4003_refresh(refresh: HeaderSource) -> (bool, Option<u16>, Vec<Option<String>>) {
    let server = Synthetic4003Server::spawn();
    let mut conn = WsConnection::new(
        format!("ws://{}/session", server.address),
        vec![(
            "Authorization".to_owned(),
            "Bearer synthetic-stale".to_owned(),
        )],
        Some(refresh),
        WsTimings {
            base_ms: 1,
            max_ms: 2,
            give_up_ms: 150,
            jitter: false,
            poll_ms: 5,
        },
        true,
    );
    conn.connect().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while conn.state() != WsState::Closed && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let closed = conn.state() == WsState::Closed;
    let close_code = conn.close_code();
    conn.close().unwrap();
    if let Some(handle) = conn.thread.take() {
        handle.join().unwrap();
    }
    let seen = server.finish();
    (closed, close_code, seen)
}

fn assert_permanent_without_retry(refresh: HeaderSource) {
    let (closed, close_code, seen) = exercise_4003_refresh(refresh);
    assert!(closed, "4003 connection did not reach Closed");
    assert_eq!(close_code, Some(4003));
    assert_eq!(seen, vec![Some("Bearer synthetic-stale".to_owned())]);
}

#[test]
fn empty_4003_refresh_is_permanent_and_does_not_replay_stale_token() {
    assert_permanent_without_retry(Arc::new(Vec::new));
}

#[test]
fn blank_4003_refresh_is_not_a_new_credential() {
    assert_permanent_without_retry(Arc::new(|| {
        vec![("Authorization".to_owned(), "Bearer   ".to_owned())]
    }));
}

#[test]
fn unchanged_4003_refresh_is_permanent() {
    assert_permanent_without_retry(Arc::new(|| {
        vec![(
            "Authorization".to_owned(),
            "Bearer synthetic-stale".to_owned(),
        )]
    }));
}

#[test]
fn different_nonempty_4003_refresh_is_installed_and_used_once() {
    let (closed, close_code, seen) = exercise_4003_refresh(Arc::new(|| {
        vec![(
            "Authorization".to_owned(),
            "Bearer synthetic-fresh".to_owned(),
        )]
    }));
    assert!(closed, "refreshed connection did not reach Closed");
    assert_eq!(close_code, Some(4003));
    assert_eq!(
        seen,
        vec![
            Some("Bearer synthetic-stale".to_owned()),
            Some("Bearer synthetic-fresh".to_owned()),
        ]
    );
}

#[test]
fn refreshed_value_that_is_not_actually_installed_does_not_retry() {
    assert_permanent_without_retry(Arc::new(|| {
        vec![(
            "authorization".to_owned(),
            "Bearer synthetic-fresh".to_owned(),
        )]
    }));
}

fn spawn_slow_drip_server() -> (std::net::SocketAddr, JoinHandle<()>) {
    const CHUNKS: usize = 8;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {CHUNKS}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        stream.flush().unwrap();
        for _ in 0..CHUNKS {
            thread::sleep(Duration::from_millis(50));
            if stream.write_all(b"x").and_then(|_| stream.flush()).is_err() {
                return;
            }
        }
    });
    (address, server)
}

fn deadline_test_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(100))
        .build()
        .unwrap()
}

#[test]
fn aggregate_response_deadline_interrupts_a_slow_drip() {
    let (address, server) = spawn_slow_drip_server();
    let started = Instant::now();
    let mut response = crate::transport_deadline::send_with_response_deadline(
        deadline_test_client().get(format!("http://{address}/")),
        crate::transport_deadline::BlockingResponseDeadline::Aggregate(Duration::from_millis(100)),
    )
    .unwrap();
    let mut body = Vec::new();
    let error = response.read_to_end(&mut body).unwrap_err();
    let elapsed = started.elapsed();
    server.join().unwrap();

    assert!(is_reqwest_timeout(&error), "{error:?}");
    assert!(elapsed < Duration::from_millis(300), "elapsed={elapsed:?}");
}

#[test]
fn streaming_response_keeps_idle_semantics_beyond_the_client_wait() {
    let (address, server) = spawn_slow_drip_server();
    let started = Instant::now();
    let mut response = crate::transport_deadline::send_with_response_deadline(
        deadline_test_client().get(format!("http://{address}/")),
        crate::transport_deadline::BlockingResponseDeadline::StreamingIdle,
    )
    .unwrap();
    let mut body = Vec::new();
    response.read_to_end(&mut body).unwrap();
    let elapsed = started.elapsed();
    server.join().unwrap();

    assert_eq!(body, b"xxxxxxxx");
    assert!(elapsed >= Duration::from_millis(300), "elapsed={elapsed:?}");
}

#[test]
fn response_deadline_dependencies_point_to_the_pure_leaf() {
    let source = |path: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        std::fs::read_to_string(path).unwrap()
    };
    let leaf = source("rust/transport_deadline.rs");
    assert!(
        !leaf.contains("crate::"),
        "deadline leaf gained a crate dependency"
    );

    let remote = source("rust/remote_transport.rs");
    assert!(!remote.contains("BlockingResponseDeadline"));
    assert!(!remote.contains("send_with_response_deadline"));

    for caller in ["rust/api.rs", "rust/upstream_proxy.rs"] {
        let source = source(caller);
        for symbol in ["BlockingResponseDeadline", "send_with_response_deadline"] {
            assert!(
                !source.contains(&format!("crate::remote_transport::{symbol}")),
                "{caller} still resolves {symbol} through remote_transport"
            );
        }
        assert!(
            source.contains("crate::transport_deadline::BlockingResponseDeadline"),
            "{caller} lacks the direct leaf deadline dependency"
        );
        assert!(
            source.contains("crate::transport_deadline::send_with_response_deadline"),
            "{caller} lacks the direct leaf send dependency"
        );
    }

    let main = source("rust/main.rs");
    assert!(
        main.lines()
            .any(|line| line.trim() == "mod transport_deadline;")
    );
}

#[test]
fn proxy_bypass_dependencies_point_to_the_pure_leaf() {
    let source = |path: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        std::fs::read_to_string(path).unwrap()
    };
    let leaf = source("rust/proxy_bypass.rs");
    assert!(
        !leaf.contains("crate::"),
        "proxy bypass leaf gained a crate dependency"
    );

    let upstream = source("rust/upstream_proxy.rs");
    assert!(upstream.contains("pub const NO_PROXY_LIST: &str ="));
    for symbol in [
        "cidr_contains",
        "host_and_port",
        "host_matches",
        "should_bypass_proxy",
        "proxy_url_for_target",
    ] {
        assert!(
            !upstream.contains(symbol),
            "upstream_proxy still contains {symbol}"
        );
    }

    let api = source("rust/api.rs");
    assert!(api.contains("crate::proxy_bypass::proxy_url_for_target"));
    assert!(!api.contains("crate::upstream_proxy::"));

    let main = source("rust/main.rs");
    assert!(main.lines().any(|line| line.trim() == "mod proxy_bypass;"));
}

#[test]
fn legacy_no_proxy_host_rules_remain_compatible() {
    use crate::proxy_bypass::should_bypass_proxy;

    assert!(should_bypass_proxy("not a URL", Some("*")));
    assert!(!should_bypass_proxy("not a URL", Some("example.com")));
    assert!(!should_bypass_proxy("https://example.com", None));
    assert!(should_bypass_proxy(
        "https://example.com",
        Some("Example.COM")
    ));
    assert!(!should_bypass_proxy(
        "https://other.example",
        Some("example.com")
    ));
    assert!(should_bypass_proxy(
        "https://example.com",
        Some("example.com:443")
    ));
    assert!(!should_bypass_proxy(
        "https://example.com",
        Some("example.com:80")
    ));
    assert!(should_bypass_proxy(
        "http://example.com:8080",
        Some("example.com:8080")
    ));
    assert!(should_bypass_proxy(
        "https://example.com",
        Some(".example.com")
    ));
    assert!(should_bypass_proxy(
        "https://a.example.com",
        Some(".example.com")
    ));
    assert!(!should_bypass_proxy(
        "https://badexample.com",
        Some(".example.com")
    ));
    assert!(should_bypass_proxy(
        "https://a.example.com",
        Some("*.example.com")
    ));
    assert!(should_bypass_proxy(
        "https://a.b.example.com",
        Some("*.example.com")
    ));
    assert!(!should_bypass_proxy(
        "https://example.com",
        Some("*.example.com")
    ));
    assert!(!should_bypass_proxy(
        "https://badexample.com",
        Some("*.example.com")
    ));
}

#[test]
fn ipv6_and_cidr_rules_do_not_treat_every_colon_as_a_port() {
    use crate::proxy_bypass::should_bypass_proxy;

    assert!(should_bypass_proxy("https://[::1]", Some("::1")));
    assert!(should_bypass_proxy("https://[::1]", Some("[::1]")));
    assert!(!should_bypass_proxy("https://[::2]", Some("::1")));
    assert!(should_bypass_proxy("https://[::1]", Some("[::1]:443")));
    assert!(should_bypass_proxy("http://[::1]:8080", Some("[::1]:8080")));
    assert!(!should_bypass_proxy(
        "http://[::1]:8080",
        Some("[::1]:8081")
    ));

    for (url, pattern) in [
        ("https://169.254.169.254", "169.254.0.0/16"),
        ("https://10.255.255.255", "10.0.0.0/8"),
        ("https://172.31.255.255", "172.16.0.0/12"),
        ("https://192.168.255.255", "192.168.0.0/16"),
        ("https://203.0.113.9", "0.0.0.0/0"),
        ("https://[2001:db8::1]", "2001:db8::/32"),
        ("https://[::1]", "::1/128"),
        ("https://[2001:db8::1]", "::/0"),
    ] {
        assert!(
            should_bypass_proxy(url, Some(pattern)),
            "{url} should bypass for {pattern}"
        );
    }
    for (url, pattern) in [
        ("https://169.255.0.1", "169.254.0.0/16"),
        ("https://11.0.0.1", "10.0.0.0/8"),
        ("https://172.32.0.1", "172.16.0.0/12"),
        ("https://192.169.0.1", "192.168.0.0/16"),
        ("https://[2001:db9::1]", "2001:db8::/32"),
        ("https://[::1]", "0.0.0.0/0"),
        ("https://203.0.113.9", "::/0"),
        ("https://10.0.0.1", "10.0.0.0/33"),
        ("https://[2001:db8::1]", "2001:db8::/129"),
    ] {
        assert!(
            !should_bypass_proxy(url, Some(pattern)),
            "{url} must use proxy for {pattern}"
        );
    }
}

#[test]
fn upstream_no_proxy_list_matches_all_of_its_synthetic_forms() {
    for url in [
        "https://localhost",
        "https://127.0.0.1",
        "https://[::1]",
        "https://169.254.169.254",
        "https://10.0.0.1",
        "https://172.16.0.1",
        "https://192.168.0.1",
        "https://anthropic.com",
        "https://api.anthropic.com",
        "https://github.com",
        "https://api.github.com",
        "https://gist.github.com",
        "https://objects.githubusercontent.com",
        "https://registry.npmjs.org",
        "https://pypi.org",
        "https://files.pythonhosted.org",
        "https://index.crates.io",
        "https://proxy.golang.org",
    ] {
        assert!(
            crate::proxy_bypass::should_bypass_proxy(
                url,
                Some(crate::upstream_proxy::NO_PROXY_LIST)
            ),
            "{url} should bypass the upstream proxy"
        );
    }
    for url in [
        "https://example.com",
        "https://11.0.0.1",
        "https://github.com.synthetic.invalid",
        "https://synthetic.invalid",
    ] {
        assert!(!crate::proxy_bypass::should_bypass_proxy(
            url,
            Some(crate::upstream_proxy::NO_PROXY_LIST),
        ));
    }
}

fn spawn_proxy_test_server(
    body: &'static str,
) -> (std::net::SocketAddr, mpsc::Receiver<String>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, request) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request_bytes = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request_bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0, "request ended before headers");
            request_bytes.extend_from_slice(&buffer[..count]);
            assert!(request_bytes.len() <= 16 * 1024);
        }
        sender
            .send(String::from_utf8(request_bytes).unwrap())
            .unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        )
        .unwrap();
    });
    (address, request, server)
}

fn proxy_decision_client(
    proxy: std::net::SocketAddr,
    no_proxy: String,
) -> reqwest::blocking::Client {
    let proxy_url = reqwest::Url::parse(&format!("http://{proxy}")).unwrap();
    reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .proxy(reqwest::Proxy::custom(move |url| {
            crate::proxy_bypass::proxy_url_for_target(&proxy_url, url, Some(no_proxy.as_str()))
        }))
        .build()
        .unwrap()
}

#[test]
fn reqwest_proxy_preserves_loopback_bypass_and_ordinary_proxying() {
    let unused_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    unused_proxy.set_nonblocking(true).unwrap();
    let unused_proxy_address = unused_proxy.local_addr().unwrap();
    let (direct_address, direct_request, direct_server) = spawn_proxy_test_server("direct");
    let client = proxy_decision_client(
        unused_proxy_address,
        format!("localhost,127.0.0.1:{}", direct_address.port()),
    );
    let body = client
        .get(format!("http://{direct_address}/direct"))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(body, "direct");
    assert!(
        direct_request
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .starts_with("GET /direct ")
    );
    assert!(
        matches!(unused_proxy.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
    direct_server.join().unwrap();

    let (proxy_address, proxied_request, proxy_server) = spawn_proxy_test_server("proxied");
    let client = proxy_decision_client(proxy_address, "localhost,127.0.0.1,::1".to_owned());
    let body = client
        .get("http://synthetic.invalid/ordinary")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(body, "proxied");
    assert!(
        proxied_request
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .starts_with("GET http://synthetic.invalid/ordinary ")
    );
    proxy_server.join().unwrap();
}

const SYNTHETIC_CLIENT_CERT: &str = r#"-----BEGIN CERTIFICATE-----
MIICxzCCAa+gAwIBAgIJAMmS1X/oKSaZMA0GCSqGSIb3DQEBCwUAMCMxITAfBgNV
BAMTGHJvdW5kMTAtc3ludGhldGljLWNsaWVudDAeFw0yMDAxMDEwMDAwMDBaFw0z
NTAxMDEwMDAwMDBaMCMxITAfBgNVBAMTGHJvdW5kMTAtc3ludGhldGljLWNsaWVu
dDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBALtDbX+4uUg0iNabP741
JakmNtUldkyEN4oAnDbl4teZfz1sAyiSO5MtcXpms1DjHggR4K5jQpyx6fUkUJ3+
4xLvmwlTmBW4EH67PhRr0d2+orgE4wZ7t+yZRxzldNgxqBlXXTo8wKCzdLccBZwn
IeF7wdzKfJDUFso1j09h26Z4JmMFtYywWG2g4fpKagL9k0svUnCjKMbDJGM3JkQf
nQmD2bBZxWYnuudYvyxLpAIIDuPivs586ku2RUTuYHLk/9bc3rhcCkNUJc8Jlaa0
uvPpjqerWfBdFk7Ks54DWim3BMrm/FdM+PuZroc20O/4i6X5qs+UWPfir+8TS95n
0nECAwEAATANBgkqhkiG9w0BAQsFAAOCAQEAJASmB2oWv1Gqy4hXtKcuozwXahmP
/bGBDL7/MrNZNxjFUecdwthRSDKvmcpzqlthdp4rE4HjnCk0WFCHPNBladr59EB7
LVoAZ/okfBE4fl468Cjk3AQ2wDxi6x5iea9AtXN7vzWmD+TOVDx6Fm9B2KvsK5JI
ScjCBW9GN6PiuhLjI1g55+j9O2E41JCoJq4SDPeGFHxki0S8Cfdk+vqd08wRfNIn
A+dPuW6UsX+FmItP+gr3jW2asZkRJA/aIEyxa8wTpwjuhNi3PcsBvV8cb2KCzhQQ
buLg2Jmg3NvPifsa6zuPui/XEhpatgWy6pM0LNTY/7syh/7dphd5sT1TAw==
-----END CERTIFICATE-----
"#;

const SYNTHETIC_CLIENT_KEY: &str = r#"-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEAu0Ntf7i5SDSI1ps/vjUlqSY21SV2TIQ3igCcNuXi15l/PWwD
KJI7ky1xemazUOMeCBHgrmNCnLHp9SRQnf7jEu+bCVOYFbgQfrs+FGvR3b6iuATj
Bnu37JlHHOV02DGoGVddOjzAoLN0txwFnCch4XvB3Mp8kNQWyjWPT2HbpngmYwW1
jLBYbaDh+kpqAv2TSy9ScKMoxsMkYzcmRB+dCYPZsFnFZie651i/LEukAggO4+K+
znzqS7ZFRO5gcuT/1tzeuFwKQ1QlzwmVprS68+mOp6tZ8F0WTsqzngNaKbcEyub8
V0z4+5muhzbQ7/iLpfmqz5RY9+Kv7xNL3mfScQIDAQABAoIBAE4PenquTxYJSC1l
g/nO/8b19g990UVuLBSr0nKT+65x/vdkqiBkbM8aN16VpxQFyMQGZ8lp+R+Gjocw
vyZNVOzU0qTdot0S4FVjyioLE+3ChOP+rYBLXE0VS+6Au+dPM8p0f5lCL+4NQI7/
8Fq6eUYcJ6DZC3n33xQlpXqqyTwny5S2qTfZy+3Qnedrad9Ka9K7N37OeRguYTPQ
eIcVf41JB9rbQYgrqw5uO8/7VN8SQm62T4L578f8nNpnz6ubAVJn02wA2rKjgl7e
CvZtlAyiIF3BQI7O7fFYuuI5MPiaphiH2jfO+kWgVnSAxQboZVPKY0Bf4RDo6s8M
DOq4x20CgYEAwJSLvD0lMluuprY4MCKlpyR0Yk8K52bb9uk0Jn9y9uhHR/RX3rlX
1XbKdXVvkNr5sGOR8h1+Gp3Juou4LOSU27gcIB1zduGmRA45b5lvHGoRTWTuTvY+
BSNNcDkYkx4UmP1Z0W++kx9y7tiYYptASDwXmawAzd3dfD4vQow8+SMCgYEA+O6k
37bf9zEZUdItCHn3Dkc34r18tMwv61hkeHovmXZruL73sVLB1B8fAf9vVnpOB4gK
H4a6n1h/EvcD3GT9sqB9Y5twpsPa1VVYYehryC4fPQ3o3fWU0o1EV9KqtS/KWk5Y
AA4f3nJb6vBmSSaXyDR7U1FLiytRpFPz65InYVsCgYBkhqYSktBx4w3eFExsRAm4
n/zovF3ywOydjMoeNnUqkcFzvAaKSrGgyiuQ+MZOFSA1hSRQADktZ6Q/7mMre/6A
WzDDStxU+CE0cUBmEu+/I1b40XDcYwmo4O6xX/yF/zO9ULKr8urGHap/Jy0Ue/oo
OsYO/4xD6kaNbmB5Gn9RhQKBgQDYTubNzydGsU+DHdMr7m+T5KbXTDi1EkkBhEmp
tuLtw01PuAGcAIGVRYW4QrIIvzZWrQu+4WABXvDtFeAw/0DEm1jZ2RRGlSHvBr5K
NaCSziEu+ItFdEThwQeGGPVlhCWd2z30rlFbBpyAxmzbW8HAonoXqCiwwe+rj5gB
N3soyQKBgQCVZV/mA190zIfY5FsFFv7G/8KUKsCGDuEmkQLJjno/YqUeYAEMuJjx
U+LfnNZi3xrdN7l2gv78gqY0nFZ7SYviNSxZJpWrRGekK2/UkFBXkA2iY5YMDRoS
ZJPnHNerM5xcRcy4sD7VMJWThS0+g542EnkU5TLIYZP7LZZ1KsxLUA==
-----END RSA PRIVATE KEY-----
"#;

struct SyntheticMtlsFiles {
    root: std::path::PathBuf,
}

impl SyntheticMtlsFiles {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "codeness-synthetic-mtls-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst),
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn write(&self, name: &str, contents: &str) -> String {
        let path = self.root.join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for SyntheticMtlsFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn valid_synthetic_mtls_identity_builds_a_reqwest_client() {
    assert!(
        mtls::mtls_identity_from_paths(None, None)
            .unwrap()
            .is_none()
    );
    let files = SyntheticMtlsFiles::new();
    let cert = files.write("client-cert.pem", SYNTHETIC_CLIENT_CERT);
    let key = files.write("client-key.pem", SYNTHETIC_CLIENT_KEY);
    let identity = mtls::mtls_identity_from_paths(Some(&cert), Some(&key))
        .unwrap()
        .unwrap_or_else(|| panic!("valid synthetic identity was discarded"));
    reqwest::blocking::Client::builder()
        .no_proxy()
        .identity(identity)
        .build()
        .unwrap();
}

#[test]
fn invalid_or_incomplete_mtls_identity_is_an_error_without_pem_disclosure() {
    let files = SyntheticMtlsFiles::new();
    let cert = files.write(
        "damaged-cert.pem",
        "-----BEGIN CERTIFICATE-----\nsynthetic-corrupt-cert-body\n-----END CERTIFICATE-----\n",
    );
    let key = files.write(
        "damaged-key.pem",
        "-----BEGIN PRIVATE KEY-----\nsynthetic-corrupt-key-body\n-----END PRIVATE KEY-----\n",
    );
    let error = mtls::mtls_identity_from_paths(Some(&cert), Some(&key))
        .err()
        .unwrap_or_else(|| panic!("damaged identity silently became no identity"));
    let message = error.to_string();
    assert!(message.contains(&cert), "{message}");
    assert!(message.contains(&key), "{message}");
    assert!(
        !message.contains("synthetic-corrupt-cert-body"),
        "{message}"
    );
    assert!(!message.contains("synthetic-corrupt-key-body"), "{message}");

    let cert_only = files.write("cert-without-key.pem", SYNTHETIC_CLIENT_CERT);
    mtls::mtls_identity_from_paths(Some(&cert_only), None)
        .err()
        .unwrap_or_else(|| panic!("certificate without a private key silently became no identity"));
}
