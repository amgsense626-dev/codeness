use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tungstenite::Message as WsMessage;

use super::{capture, gates, keyterms, language, protocol, session, stt};

type ServerSocket = tungstenite::WebSocket<TcpStream>;

#[derive(Clone, Debug, Default)]
struct Handshake {
    uri: String,
    headers: Vec<(String, String)>,
}

fn spawn_ws_server<F>(handler: F) -> (String, Arc<Mutex<Handshake>>, thread::JoinHandle<()>)
where
    F: FnOnce(ServerSocket) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let handshake = Arc::new(Mutex::new(Handshake::default()));
    let captured = Arc::clone(&handshake);
    let join = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept loopback");
        let socket = tungstenite::accept_hdr(
            stream,
            move |request: &tungstenite::handshake::server::Request,
                  response: tungstenite::handshake::server::Response| {
                let mut handshake = captured.lock().expect("handshake lock");
                handshake.uri = request.uri().to_string();
                handshake.headers = request
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_owned(),
                            value.to_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect();
                Ok(response)
            },
        );
        let socket = match socket {
            Ok(socket) => socket,
            Err(error) => panic!("ws test server handshake failed: {error}"),
        };
        handler(socket);
    });
    (format!("ws://{address}"), handshake, join)
}

fn set_plain_read_timeout(socket: &mut ServerSocket, timeout: Duration) {
    socket
        .get_mut()
        .set_read_timeout(Some(timeout))
        .expect("set read timeout");
}

/// Accept the next connection with a deadline, so a worker that never dials
/// (no replay, no retry) fails the test instead of parking the server thread on
/// a blocking `accept` forever.
///
/// The listener must already be non-blocking; the accepted stream is switched
/// back to blocking because the `tungstenite` handshake reads in a loop and a
/// non-blocking socket would fail it with `WouldBlock`.
fn accept_within(listener: &TcpListener, timeout: Duration, what: &str) -> TcpStream {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream
                    .set_nonblocking(false)
                    .expect("blocking accepted stream");
                return stream;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if std::time::Instant::now() >= deadline {
                    panic!("no connection arrived for {what} within {timeout:?}");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accept for {what} failed: {error}"),
        }
    }
}

/// Each test binds a loopback socket and drives frames; serialise them so a
/// loaded host cannot reset another test's just-accepted connection.
fn voice_loopback_test_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::voice::loopback_test_lock()
}

#[test]
fn stt_handshake_first_frame_audio_and_close_stream() {
    let _serial = voice_loopback_test_lock();
    let (url, handshake, server) = spawn_ws_server(|mut socket| {
        match socket.read().expect("keepalive frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("first frame was not KeepAlive: {other:?}"),
        }
        match socket.read().expect("audio frame") {
            WsMessage::Binary(bytes) => assert_eq!(&bytes[..], b"audio-bytes"),
            other => panic!("second frame was not audio: {other:?}"),
        }
        match socket.read().expect("close stream frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::CLOSE_STREAM_MSG),
            other => panic!("third frame was not CloseStream: {other:?}"),
        }
        socket
            .send(WsMessage::text(
                r#"{"type":"TranscriptText","data":"hello world"}"#,
            ))
            .expect("transcript text");
        socket
            .send(WsMessage::text(r#"{"type":"TranscriptEndpoint"}"#))
            .expect("transcript endpoint");
        set_plain_read_timeout(&mut socket, Duration::from_millis(150));
        match socket.read() {
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Ok(other) => panic!("audio or control frame after CloseStream: {other:?}"),
            Err(error) => panic!("unexpected read after CloseStream: {error}"),
        }
    });

    let options = protocol::StreamOptions {
        language: "en",
        keyterms: &[],
        nova3: false,
    };
    let stream_url = protocol::stream_url(&url, &options);
    let mut client = stt::connect(&stream_url, "test-token").expect("voice stream connect");
    assert!(client.send_audio(b"audio-bytes"));
    assert_eq!(
        client.finalize(),
        stt::FinalizeSource::PostCloseStreamEndpoint
    );
    assert_eq!(client.take_pending(), "hello world");
    // Legacy drops audio once CloseStream has gone out.
    assert!(!client.send_audio(b"late-audio"));

    server.join().expect("server thread");
    client.close();

    let handshake = handshake.lock().expect("handshake lock");
    let expected_prefix = format!(
        "{}?encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language=en",
        protocol::VOICE_STREAM_PATH
    );
    assert_eq!(handshake.uri, expected_prefix);
    let header = |name: &str| {
        handshake
            .headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(header("authorization"), Some("Bearer test-token"));
    assert_eq!(header("x-app"), Some("cli"));
    let user_agent = header("user-agent").expect("User-Agent header");
    assert!(user_agent.starts_with("claude-cli/"), "{user_agent}");
}

#[test]
fn stt_ws_close_promotes_pending_interim() {
    let _serial = voice_loopback_test_lock();
    let (url, _handshake, server) = spawn_ws_server(|mut socket| {
        match socket.read().expect("keepalive frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("first frame was not KeepAlive: {other:?}"),
        }
        socket
            .send(WsMessage::text(
                r#"{"type":"TranscriptText","data":"pending words"}"#,
            ))
            .expect("transcript text");
        // Wait for the client's CloseStream, then close the socket without an
        // endpoint: this is the path where the close handler must promote the
        // last interim, and it keeps the test deterministic (the text frame is
        // delivered before the close frame).
        match socket.read().expect("close stream frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::CLOSE_STREAM_MSG),
            other => panic!("expected CloseStream, got {other:?}"),
        }
        socket
            .send(WsMessage::Close(None))
            .expect("server close frame");
    });

    let mut client = stt::connect(&url, "test-token").expect("voice stream connect");
    assert_eq!(client.finalize(), stt::FinalizeSource::WsClose);
    // The close handler promotes the last interim so no text is lost.
    assert_eq!(client.take_pending(), "pending words");
    assert!(
        client
            .take_events()
            .contains(&stt::VoiceEvent::Final("pending words".to_owned()))
    );
    server.join().expect("server thread");
}

#[test]
fn stt_4xx_upgrade_is_rejected() {
    let _serial = voice_loopback_test_lock();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept loopback");
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).expect("read request");
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        stream
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .expect("write rejection");
        stream.flush().expect("flush rejection");
    });

    let error = match stt::connect(&format!("ws://{address}"), "bad-token") {
        Ok(_) => panic!("a 401 upgrade must not connect"),
        Err(error) => error,
    };
    assert_eq!(error, stt::ConnectError::UpgradeRejected { status: 401 });
    assert!(error.is_client_error());
    assert_eq!(
        error.to_string(),
        "WebSocket upgrade rejected with HTTP 401"
    );
    server.join().expect("server thread");
}

#[test]
fn stt_rejects_header_injection_and_non_websocket_urls_before_connecting() {
    let token = stt::connect("ws://127.0.0.1:1/voice", "bearer\r\nX-Injected: 1");
    assert!(matches!(token, Err(stt::ConnectError::Transport(_))));
    let scheme = stt::connect("https://127.0.0.1:1/voice", "token");
    assert!(matches!(scheme, Err(stt::ConnectError::Transport(_))));
}

#[test]
fn stt_connect_deadline_bounds_a_stalled_upgrade() {
    let _serial = voice_loopback_test_lock();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept loopback");
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        thread::sleep(Duration::from_millis(750));
    });

    let started = std::time::Instant::now();
    let error = match stt::connect_with_timeout(
        &format!("ws://{address}/voice"),
        "test-token",
        Duration::from_millis(200),
    ) {
        Ok(_) => panic!("a server that never upgrades must hit the deadline"),
        Err(error) => error,
    };
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "connect blocked for {:?}",
        started.elapsed()
    );
    assert!(
        matches!(&error, stt::ConnectError::Transport(message) if message.contains("timed out")),
        "{error}"
    );
    server.join().expect("server thread");
}

#[test]
fn protocol_query_matches_legacy_order() {
    let _serial = voice_loopback_test_lock();
    let options = protocol::StreamOptions {
        language: "en",
        keyterms: &[],
        nova3: false,
    };
    assert_eq!(
        protocol::query_string(&options),
        "encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language=en"
    );
    assert_eq!(
        protocol::stream_url("ws://127.0.0.1:9000", &options),
        format!(
            "ws://127.0.0.1:9000{}?{}",
            protocol::VOICE_STREAM_PATH,
            protocol::query_string(&options)
        )
    );
}

#[test]
fn protocol_nova3_and_keyterms_are_appended() {
    let _serial = voice_loopback_test_lock();
    let keyterms = vec![
        "hello world".to_owned(),
        "TypeScript".to_owned(),
        "a&b=c".to_owned(),
        "日本語".to_owned(),
    ];
    let options = protocol::StreamOptions {
        language: "fr",
        keyterms: &keyterms,
        nova3: true,
    };
    assert_eq!(
        protocol::query_string(&options),
        "encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language=fr&use_conversation_engine=true&stt_provider=deepgram-nova3&keyterms=hello+world&keyterms=TypeScript&keyterms=a%26b%3Dc&keyterms=%E6%97%A5%E6%9C%AC%E8%AA%9E"
    );
}

#[test]
fn protocol_stream_options_reject_unbounded_or_unsafe_fields() {
    let valid_terms = vec!["TypeScript".to_owned(), "日本語".to_owned()];
    let valid = protocol::StreamOptions {
        language: "en-US",
        keyterms: &valid_terms,
        nova3: false,
    };
    assert_eq!(valid.validate(), Ok(()));

    for language in ["", "zz", "english", "en;rm -rf", "en\r\nx"] {
        let options = protocol::StreamOptions {
            language,
            keyterms: &[],
            nova3: false,
        };
        assert!(options.validate().is_err(), "{language:?}");
    }

    let too_many = vec!["term".to_owned(); protocol::MAX_KEYTERMS + 1];
    assert!(
        protocol::StreamOptions {
            language: "en",
            keyterms: &too_many,
            nova3: false,
        }
        .validate()
        .is_err()
    );
    for invalid in [
        String::new(),
        "   ".to_owned(),
        "x".repeat(protocol::MAX_KEYTERM_UTF16 + 1),
        "line\nbreak".to_owned(),
        "nul\0byte".to_owned(),
    ] {
        let terms = [invalid.clone()];
        assert!(
            protocol::StreamOptions {
                language: "en",
                keyterms: &terms,
                nova3: false,
            }
            .validate()
            .is_err(),
            "{invalid:?}"
        );
    }
}

#[test]
fn protocol_transcript_text_is_an_interim() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    assert_eq!(
        accumulator.push_text("hello"),
        vec![protocol::TranscriptEvent::Interim("hello".to_owned())]
    );
    assert_eq!(accumulator.pending_interim(), Some("hello"));
    assert_eq!(accumulator.take_pending(), "");
}

#[test]
fn protocol_endpoint_finalizes_exactly_once() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    accumulator.push_text("hello world");
    assert_eq!(
        accumulator.endpoint(),
        Some(protocol::TranscriptEvent::Final("hello world".to_owned()))
    );
    assert_eq!(accumulator.endpoint(), None);
    assert_eq!(accumulator.take_pending(), "hello world");
    // Draining is one-shot, like `accumulatedRef.current = ''`.
    assert_eq!(accumulator.take_pending(), "");
}

#[test]
fn protocol_close_promotion_keeps_pending_text() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    accumulator.push_text("pending words");
    assert_eq!(
        accumulator.promote_pending(),
        Some(protocol::TranscriptEvent::Final("pending words".to_owned()))
    );
    assert_eq!(accumulator.promote_pending(), None);
    assert_eq!(accumulator.take_pending(), "pending words");
}

#[test]
fn protocol_non_cumulative_text_auto_finalizes_the_previous_segment() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    accumulator.push_text("hello");
    assert_eq!(
        accumulator.push_text("a different sentence"),
        vec![
            protocol::TranscriptEvent::Final("hello".to_owned()),
            protocol::TranscriptEvent::Interim("a different sentence".to_owned()),
        ]
    );
    assert_eq!(
        accumulator.endpoint(),
        Some(protocol::TranscriptEvent::Final(
            "a different sentence".to_owned()
        ))
    );
    assert_eq!(accumulator.take_pending(), "hello a different sentence");

    // Nova 3 revisions break the prefix check, so legacy disables the
    // auto-finalize arm for it; the cumulative interim is never duplicated.
    let mut nova3 = protocol::TranscriptAccumulator::new(true);
    nova3.push_text("Hello?");
    assert_eq!(
        nova3.push_text("Hello."),
        vec![protocol::TranscriptEvent::Interim("Hello.".to_owned())]
    );
}

#[test]
fn protocol_transcript_accumulator_caps_partial_and_final_text() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    let oversized = "a".repeat(protocol::MAX_TRANSCRIPT_BYTES + 4096);
    let events = accumulator.push_text(&oversized);
    let [protocol::TranscriptEvent::Interim(interim)] = events.as_slice() else {
        panic!("expected one bounded interim, got {events:?}");
    };
    assert_eq!(interim.len(), protocol::MAX_TRANSCRIPT_BYTES);
    assert!(accumulator.take_truncated());
    assert_eq!(
        accumulator.pending_interim().map(str::len),
        Some(protocol::MAX_TRANSCRIPT_BYTES)
    );

    let protocol::TranscriptEvent::Final(final_text) = accumulator
        .endpoint()
        .expect("endpoint finalizes the interim")
    else {
        panic!("endpoint must produce a final event");
    };
    assert_eq!(final_text.len(), protocol::MAX_TRANSCRIPT_BYTES);
    assert_eq!(
        accumulator.take_pending().len(),
        protocol::MAX_TRANSCRIPT_BYTES
    );
}

#[test]
fn protocol_transcript_cap_preserves_utf8_boundaries() {
    let _serial = voice_loopback_test_lock();
    let mut accumulator = protocol::TranscriptAccumulator::new(false);
    accumulator.push_text("ab");
    accumulator.endpoint().expect("commit the prefix");
    // `ab` plus the joining space leaves an odd number of bytes, so a naive
    // byte truncation would split the next two-byte character.
    let oversized = "é".repeat(protocol::MAX_TRANSCRIPT_BYTES / 2 + 16);
    let events = accumulator.push_text(&oversized);
    let [protocol::TranscriptEvent::Interim(interim)] = events.as_slice() else {
        panic!("expected one bounded interim, got {events:?}");
    };
    assert!(interim.len() < protocol::MAX_TRANSCRIPT_BYTES);
    assert!(interim.is_char_boundary(interim.len()));
    assert!(interim.chars().all(|ch| ch == 'é'));
    assert!(accumulator.take_truncated());
}

#[test]
fn stt_transcript_overflow_surfaces_an_explicit_truncation_error() {
    let _serial = voice_loopback_test_lock();
    let (url, _handshake, server) = spawn_ws_server(|mut socket| {
        match socket.read().expect("keepalive frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("first frame was not KeepAlive: {other:?}"),
        }
        for index in 0..6 {
            let chunk = format!("{index}").repeat(200_000);
            let text = serde_json::json!({
                "type": "TranscriptText",
                "data": chunk,
            })
            .to_string();
            socket.send(WsMessage::text(text)).expect("transcript text");
            socket
                .send(WsMessage::text(r#"{"type":"TranscriptEndpoint"}"#))
                .expect("transcript endpoint");
        }
        match socket.read().expect("close stream frame") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::CLOSE_STREAM_MSG),
            other => panic!("expected CloseStream, got {other:?}"),
        }
        socket
            .send(WsMessage::Close(None))
            .expect("server close frame");
    });

    let mut client = stt::connect(&url, "test-token").expect("voice stream connect");
    let mut events = Vec::new();
    for _ in 0..8 {
        events.extend(client.poll());
        thread::sleep(Duration::from_millis(5));
    }
    client.finalize();
    events.extend(client.take_events());
    assert!(
        events.iter().any(|event| matches!(
            event,
            stt::VoiceEvent::TranscriptError(message)
                if message.contains("transcript exceeded") && message.contains("truncated")
        )),
        "missing explicit truncation error: {events:?}"
    );
    assert!(client.take_pending().len() <= protocol::MAX_TRANSCRIPT_BYTES);
    server.join().expect("server thread");
}

#[test]
fn protocol_parser_accepts_the_four_server_shapes() {
    let _serial = voice_loopback_test_lock();
    assert_eq!(
        protocol::parse_server_message(r#"{"type":"TranscriptText","data":"hi"}"#),
        Some(protocol::ServerMessage::TranscriptText("hi".to_owned()))
    );
    assert_eq!(
        protocol::parse_server_message(r#"{"type":"TranscriptEndpoint"}"#),
        Some(protocol::ServerMessage::TranscriptEndpoint)
    );
    assert_eq!(
        protocol::parse_server_message(r#"{"type":"TranscriptError","error_code":"bad"}"#),
        Some(protocol::ServerMessage::TranscriptError("bad".to_owned()))
    );
    assert_eq!(
        protocol::parse_server_message(r#"{"type":"error","message":"nope"}"#),
        Some(protocol::ServerMessage::Error("nope".to_owned()))
    );
    assert_eq!(protocol::parse_server_message("not json"), None);
    assert_eq!(
        protocol::parse_server_message(r#"{"type":"unknown"}"#),
        None
    );
}

#[test]
fn language_normalizes_codes_names_and_falls_back() {
    let _serial = voice_loopback_test_lock();
    let code = |value: &str| language::normalize_language(Some(value));
    assert_eq!(code("EN-us").code, "en");
    assert_eq!(code("Español").code, "es");
    assert_eq!(code("français").code, "fr");
    assert_eq!(code("日本語").code, "ja");
    assert_eq!(code("de-DE").code, "de");
    assert_eq!(code("türkçe").code, "tr");
    assert_eq!(code("Bahasa Indonesia").code, "id");
    assert_eq!(code("pt-BR").code, "pt");
    assert_eq!(code("en").fell_back_from, None);
    assert_eq!(language::normalize_language(None).code, "en");
    let blank = language::normalize_language(Some("   "));
    assert_eq!(blank.code, "en");
    assert_eq!(blank.fell_back_from, None);
    let fallback = code("Klingon");
    assert_eq!(fallback.code, "en");
    assert_eq!(fallback.fell_back_from.as_deref(), Some("Klingon"));
}

#[test]
fn gates_stream_base_url_prefers_override_and_rewrites_scheme() {
    let _serial = voice_loopback_test_lock();
    let resolve = |voice: Option<&str>, anthropic: Option<&str>| {
        gates::stream_base_url_from(|name| match name {
            "VOICE_STREAM_BASE_URL" => voice.map(str::to_owned),
            "ANTHROPIC_BASE_URL" => anthropic.map(str::to_owned),
            _ => None,
        })
    };
    assert_eq!(
        resolve(Some("http://127.0.0.1:1234"), Some("https://proxy.test")).unwrap(),
        "ws://127.0.0.1:1234"
    );
    assert_eq!(
        resolve(None, Some("https://proxy.test")).unwrap(),
        "wss://proxy.test"
    );
    assert_eq!(
        resolve(Some("wss://voice.test"), Some("https://proxy.test")).unwrap(),
        "wss://voice.test"
    );
    assert_eq!(resolve(None, None).unwrap(), "wss://api.anthropic.com");
    assert!(resolve(Some("ftp://voice.test"), None).is_err());
    assert!(resolve(Some("not a url"), None).is_err());
}

#[test]
fn gates_voice_allowed_uses_the_presence_and_on_rule() {
    let _serial = voice_loopback_test_lock();
    assert!(!gates::voice_allowed_value(None));
    for closed in ["", "  ", "0", "false", "FALSE", "no", "off", " off "] {
        assert!(
            !gates::voice_allowed_value(Some(closed)),
            "{closed:?} must stay closed"
        );
    }
    for open in ["1", "true", "yes", "on", "2", "anything"] {
        assert!(
            gates::voice_allowed_value(Some(open)),
            "{open:?} must open the surface"
        );
    }
}

#[test]
fn gates_access_token_prefers_resolved_then_stored() {
    let _serial = voice_loopback_test_lock();
    let directory = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        gates::access_token(Some("resolved-token"), directory.path()),
        Some("resolved-token".to_owned())
    );
    assert_eq!(gates::access_token(Some("   "), directory.path()), None);
    std::fs::write(
        directory.path().join("oauth.json"),
        r#"{"access_token":"stored-token"}"#,
    )
    .expect("write oauth.json");
    assert_eq!(
        gates::access_token(None, directory.path()),
        Some("stored-token".to_owned())
    );
}

// ─── Keyterms (`src/services/voiceKeyterms.ts`) ─────────────────────────────
//
// Every expected vector below was produced by running the REAL legacy module
// under bun with `getProjectRoot`/`getBranch` mocked (NODE_ENV=test), so the
// pins are oracle-verified, not re-derived from the port.

fn keyterms_globals() -> Vec<String> {
    keyterms::GLOBAL_KEYTERMS
        .iter()
        .map(|term| (*term).to_owned())
        .collect()
}

#[test]
fn keyterms_split_identifier_matches_legacy() {
    let cases: &[(&str, &[&str])] = &[
        ("feat/voice-keyterms", &["feat", "voice", "keyterms"]),
        ("camelCaseName", &["camel", "Case", "Name"]),
        ("PascalCase", &["Pascal", "Case"]),
        ("snake_case_name", &["snake", "case", "name"]),
        ("a-bb-ccc", &["ccc"]),
        ("HTTPServer", &["HTTPServer"]),
        ("parseJSONData", &["parse", "JSONData"]),
        (
            "src/services/voiceKeyterms.ts",
            &["src", "services", "voice", "Keyterms"],
        ),
        ("", &[]),
    ];
    for (input, expected) in cases {
        assert_eq!(
            keyterms::split_identifier(input),
            expected
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>(),
            "{input:?}"
        );
    }
    assert_eq!(
        keyterms::split_identifier(&"x".repeat(20)),
        vec!["x".repeat(20)]
    );
    assert!(keyterms::split_identifier(&"x".repeat(21)).is_empty());
}

#[test]
fn keyterms_file_name_words_match_legacy() {
    assert!(keyterms::file_name_words(".gitignore").is_empty());
    assert_eq!(keyterms::file_name_words("foo.tar.gz"), vec!["foo", "tar"]);
    assert_eq!(
        keyterms::file_name_words("MyComponent.test.tsx"),
        vec!["Component", "test"]
    );
    assert_eq!(keyterms::file_name_words("foo."), vec!["foo"]);
    assert_eq!(
        keyterms::file_name_words("E:\\work\\src\\voiceKeyterms.ts"),
        vec!["voice", "Keyterms"]
    );
}

#[test]
fn keyterms_build_order_dedup_and_cap() {
    // No context: exactly the globals, in order.
    assert_eq!(
        keyterms::build_keyterms(None, None, None),
        keyterms_globals()
    );

    // Project basename stays ONE term; branch splits; duplicates collapse.
    let mut expected = keyterms_globals();
    expected.extend(["codeness-code-main", "feat", "voice", "Keyterms"].map(str::to_owned));
    assert_eq!(
        keyterms::build_keyterms(
            Some("E:\\work\\codeness-code-main"),
            Some("feat/voiceKeyterms"),
            None
        ),
        expected
    );
    assert_eq!(
        keyterms::build_keyterms(Some("/home/u/worktree"), Some("worktree/worktree"), None),
        keyterms_globals()
    );
    // 2-char and 51-char basenames are skipped; 50 chars is kept.
    assert_eq!(
        keyterms::build_keyterms(Some("/tmp/ab"), None, None),
        keyterms_globals()
    );
    assert_eq!(
        keyterms::build_keyterms(Some(&format!("/tmp/{}", "y".repeat(51))), None, None),
        keyterms_globals()
    );
    let mut expected50 = keyterms_globals();
    expected50.push("y".repeat(50));
    assert_eq!(
        keyterms::build_keyterms(Some(&format!("/tmp/{}", "y".repeat(50))), None, None),
        expected50
    );

    // Recent files fill remaining slots; the loop breaks BEFORE a file once
    // the set has 50 terms, but one file may overshoot and is then truncated.
    let mut files: Vec<String> = (0..31).map(|i| format!("file{i}name.rs")).collect();
    files.push("alpha-beta-gamma.rs".to_owned());
    files.push("never-reached.rs".to_owned());
    let mut expected = keyterms_globals();
    expected.extend(["codeness-code-main", "feat", "voice", "Keyterms"].map(str::to_owned));
    expected.extend((0..31).map(|i| format!("file{i}name")));
    expected.push("alpha".to_owned());
    assert_eq!(expected.len(), 50);
    assert_eq!(
        keyterms::build_keyterms(
            Some("E:\\work\\codeness-code-main"),
            Some("feat/voiceKeyterms"),
            Some(&files)
        ),
        expected
    );
}

/// Env pins with restore-on-drop, the pattern session.rs's own tests use.
///
/// This type does not lock by itself: a test may hold several instances at
/// once (the missing-token test pins two generations), so it must be declared
/// *after* the test's [`crate::test_support::CwdGuard`], which owns the one
/// binary-wide env/cwd lock. Drop order then restores these values while that
/// lock is still held.
struct PinnedEnv {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl PinnedEnv {
    fn set(pairs: &[(&'static str, Option<String>)]) -> Self {
        let mut saved = Vec::new();
        for (name, value) in pairs {
            saved.push((*name, std::env::var_os(name)));
            // SAFETY: the test holds `CwdGuard`, which takes the one
            // binary-wide lock every env test uses; every value is restored by
            // Drop below while that lock is still held.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        Self { saved }
    }
}

impl Drop for PinnedEnv {
    fn drop(&mut self) {
        for (name, value) in self.saved.drain(..) {
            // SAFETY: same held-lock guarantee as set(); restoring.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

/// `SessionConfig::from_environment` threads the user `language` setting and
/// the keyterm list into the socket URL. Hermetic: config home, legacy home
/// and cwd are tempdirs; the project carries a hand-written `.git/HEAD` so
/// `git_state::get_branch` is deterministic; no network or microphone.
#[test]
fn session_config_threads_language_and_keyterms() {
    let _serial = voice_loopback_test_lock();
    let home = tempfile::tempdir().expect("config home");
    let legacy = tempfile::tempdir().expect("legacy home");
    let project = tempfile::tempdir().expect("project");
    let project_dir = project.path().join("voice-proj");
    std::fs::create_dir_all(project_dir.join(".git")).expect("git dir");
    std::fs::write(
        project_dir.join(".git").join("HEAD"),
        "ref: refs/heads/feat/voiceKeyterms\n",
    )
    .expect("HEAD");
    std::fs::write(
        home.path().join("oauth.json"),
        r#"{"access_token":"stored-token"}"#,
    )
    .expect("oauth");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"language":"Japanese"}"#,
    )
    .expect("settings");

    // Declared before `PinnedEnv` so the lock outlives the env restore; the
    // guard owns both the process cwd and the binary-wide env lock.
    let _cwd = crate::test_support::CwdGuard::enter(&project_dir);
    let _env = PinnedEnv::set(&[
        ("VOICE_STREAM_BASE_URL", Some("wss://voice.test".to_owned())),
        ("ANTHROPIC_BASE_URL", Some(String::new())),
        (
            "CLAUDE_CONFIG_DIR",
            Some(legacy.path().to_string_lossy().into_owned()),
        ),
        (
            "CODENESS_CONFIG_DIR",
            Some(home.path().to_string_lossy().into_owned()),
        ),
        ("CLAUDE_CODE_USE_COWORK_PLUGINS", Some("0".to_owned())),
    ]);

    let mut expected_terms = keyterms_globals();
    expected_terms.extend(["voice-proj", "feat", "voice", "Keyterms"].map(str::to_owned));
    let expected_url = |language: &str| {
        protocol::stream_url(
            "wss://voice.test",
            &protocol::StreamOptions {
                language,
                keyterms: &expected_terms,
                nova3: false,
            },
        )
    };

    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(config.url, expected_url("ja"));
    assert_eq!(config.token, "stored-token");

    // Unsupported language falls back to en; keyterms unchanged.
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"language":"Klingon"}"#,
    )
    .expect("settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(config.url, expected_url("en"));

    // Non-string setting is ignored the way `as_str` ignores it in /voice.
    std::fs::write(home.path().join("settings.json"), r#"{"language":42}"#).expect("settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(config.url, expected_url("en"));

    // Absent setting: legacy default en.
    std::fs::remove_file(home.path().join("settings.json")).expect("remove settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(config.url, expected_url("en"));
}

/// `SessionConfig::from_environment`'s two refusal arms.
///
/// `rust/tty.rs:17961 start_voice_capture` turns both into the status row it
/// shows when a hold cannot open a take, and neither had an assertion: the
/// happy-path test above always writes `oauth.json` and a valid base URL, so a
/// regression that swapped the login hint for an empty string, or that let a
/// malformed `VOICE_STREAM_BASE_URL` reach the socket as a panic, would have
/// stayed green. Hermetic: no socket is opened and no microphone is touched —
/// both arms return before either exists.
#[test]
fn session_config_names_a_missing_token_and_a_malformed_endpoint() {
    let _serial = voice_loopback_test_lock();
    let home = tempfile::tempdir().expect("config home");

    let _process = crate::test_support::CwdGuard::hold();
    // No `oauth.json`: legacy's `voice.ts:25` hint, byte-for-byte. The base URL
    // resolves (it is read first), so the token read is the only thing that can
    // fail here.
    let _no_token_env = PinnedEnv::set(&[
        ("VOICE_STREAM_BASE_URL", Some("wss://voice.test".to_owned())),
        ("ANTHROPIC_BASE_URL", Some(String::new())),
        // `USER_TYPE=ant` would let `CLAUDE_BRIDGE_OAUTH_TOKEN` substitute for
        // the stored record, which is a different arm.
        ("USER_TYPE", None),
        ("CLAUDE_BRIDGE_OAUTH_TOKEN", None),
    ]);
    assert_eq!(
        session::SessionConfig::from_environment(home.path()),
        Err(gates::LOGIN_HINT.to_owned())
    );

    // A stored token but an endpoint that cannot become a ws(s) URL: the
    // gate's own message, not a panic and not a half-built config.
    std::fs::write(
        home.path().join("oauth.json"),
        r#"{"access_token":"stored-token"}"#,
    )
    .expect("oauth");
    let _bad_endpoint_env = PinnedEnv::set(&[(
        "VOICE_STREAM_BASE_URL",
        Some("postgres://voice.test".to_owned()),
    )]);
    let message = session::SessionConfig::from_environment(home.path())
        .expect_err("an unusable base URL must be refused");
    assert!(
        message.contains("VOICE_STREAM_BASE_URL must be an http(s) or ws(s) URL"),
        "unexpected refusal: {message}"
    );
}

/// `voice::session::production_capture` is the seam link `tty.rs` reaches
/// through `VoiceSession::start_production`: it must be capture's own
/// `Recorder`, and its failure text must be that recorder's.
///
/// The assertion is branch-honest rather than skipped. A refusal is asserted to
/// carry one of [`capture::CaptureError`]'s own `Display` renderings — a stub
/// returning a fixed string, or a second backend with its own wording, fails —
/// and `NoDevice` additionally requires `device_count() == 0` so the machine's
/// state and the seam's answer cannot disagree. A successful open asserts the
/// 16 kHz mono framing and that `stop` closed the handle. Neither branch treats
/// "no audio happened" as a pass.
#[test]
fn production_capture_is_the_wave_in_recorder() {
    let _serial = voice_loopback_test_lock();
    match session::production_capture() {
        Ok(mut source) => {
            assert!(
                capture::device_count() > 0,
                "production_capture() opened a device while waveInGetNumDevs() reports none"
            );
            assert!(source.is_active(), "a successful open must be active");
            // The frame `stt::send_audio` receives must still be 100 ms of
            // 16 kHz mono s16le; `buffer_bytes` is capture's own arithmetic, so
            // this fails if the seam ever wraps a source with a different frame.
            assert_eq!(
                capture::buffer_bytes(capture::RECORDING_SAMPLE_RATE, capture::RECORDING_CHANNELS),
                3_200
            );
            source.stop();
            assert!(!source.is_active(), "stop() must close the device");
            assert_eq!(source.poll_chunk(Duration::ZERO), None);
        }
        Err(message) => {
            // Any of [`capture::CaptureError`]'s four open refusals may come
            // back on a real host (busy device, privacy store, a driver that
            // will not take 16 kHz mono), so the shape is what is pinned: the
            // text must be one of the recorder's own `Display` renderings. A
            // seam that wrapped another backend, or that swallowed the error
            // into its own wording, produces a message outside this set.
            let no_device = capture::CaptureError::NoDevice.to_string();
            let is_recorder_text = message == no_device
                || [
                    "waveInOpen failed (MMRESULT ",
                    "waveInPrepareHeader failed (MMRESULT ",
                    "waveInAddBuffer failed (MMRESULT ",
                    "waveInStart failed (MMRESULT ",
                ]
                .iter()
                .any(|prefix| message.starts_with(prefix));
            assert!(
                is_recorder_text,
                "the seam must report capture's own error, not a wrapper's: {message:?}"
            );
            if message == no_device {
                assert_eq!(
                    capture::device_count(),
                    0,
                    "a counted device cannot produce NoDevice"
                );
            }
        }
    }
}

// ─── Dictation language (`voice.ts:126-148`, `useVoice.ts:114-134`) ─────────
//
// `src/` has no `dictationLanguage` / `voiceLanguage` key: dictation language
// IS the one `language` setting (`utils/settings/types.ts:680-681`, "Preferred
// language for Claude responses and voice dictation"), which both
// `voice.ts:126` and `useVoice.ts:404,747` reduce with
// `normalizeLanguageForSTT`. The three tests below pin that the setting reaches
// the request, that an unset/invalid one is legacy's `en`, and that the enable
// note's counter matches `voice.ts:128-145`.

/// The setting reaches the STT request; unset or unsupported is legacy's `en`.
///
/// The assertions are on `SessionConfig::from_environment`'s URL, i.e. on the
/// query string `stt::connect` dials — not on `normalize_language` alone (that
/// is `language_normalizes_codes_names_and_falls_back`'s job). A regression that
/// dropped the read, or that read the wrong settings source, fails here.
#[test]
fn session_config_sends_the_language_setting_and_defaults_to_legacy_en() {
    let _serial = voice_loopback_test_lock();
    let home = tempfile::tempdir().expect("config home");
    let legacy = tempfile::tempdir().expect("legacy home");
    // A neutral cwd: the merged read consults `${cwd}/.claude/settings.json`,
    // and the repo's own file must not decide this test.
    let project = tempfile::tempdir().expect("project");
    let _cwd = crate::test_support::CwdGuard::enter(project.path());
    let _env = PinnedEnv::set(&[
        ("VOICE_STREAM_BASE_URL", Some("wss://voice.test".to_owned())),
        ("ANTHROPIC_BASE_URL", Some(String::new())),
        (
            "CLAUDE_CONFIG_DIR",
            Some(legacy.path().to_string_lossy().into_owned()),
        ),
        (
            "CODENESS_CONFIG_DIR",
            Some(home.path().to_string_lossy().into_owned()),
        ),
    ]);
    std::fs::write(
        home.path().join("oauth.json"),
        r#"{"access_token":"stored-token"}"#,
    )
    .expect("oauth");

    let language_of = |config: &session::SessionConfig| {
        config
            .url
            .split("language=")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .expect("the request must carry a language= parameter")
            .to_owned()
    };

    // A supported preference: the exact code lands in the query.
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"language":"japanese"}"#,
    )
    .expect("settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(language_of(&config), "ja");

    // A BCP-47 tag is reduced to its primary subtag.
    std::fs::write(home.path().join("settings.json"), r#"{"language":"pt-BR"}"#).expect("settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(language_of(&config), "pt");

    // Unsupported but non-empty: legacy's `en`, never the raw value.
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"language":"Klingon"}"#,
    )
    .expect("settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(language_of(&config), "en");

    // Never set: `DEFAULT_STT_LANGUAGE` (`useVoice.ts:125`).
    std::fs::remove_file(home.path().join("settings.json")).expect("remove settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert_eq!(language_of(&config), language::DEFAULT_STT_LANGUAGE);
    assert_eq!(language_of(&config), "en");
}

/// Legacy reads the **merged** settings chain (`getInitialSettings()`), so a
/// `language` in project settings counts. Reading only the user source used to
/// drop it silently.
#[test]
fn session_config_reads_language_from_the_merged_chain_not_only_the_user_source() {
    let _serial = voice_loopback_test_lock();
    let home = tempfile::tempdir().expect("config home");
    let legacy = tempfile::tempdir().expect("legacy home");
    let project = tempfile::tempdir().expect("project");
    std::fs::create_dir_all(project.path().join(".claude")).expect("project .claude");
    // Declared before `PinnedEnv` so the env/cwd lock outlives its restore.
    let _cwd = crate::test_support::CwdGuard::enter(project.path());
    let _env = PinnedEnv::set(&[
        ("VOICE_STREAM_BASE_URL", Some("wss://voice.test".to_owned())),
        ("ANTHROPIC_BASE_URL", Some(String::new())),
        (
            "CLAUDE_CONFIG_DIR",
            Some(legacy.path().to_string_lossy().into_owned()),
        ),
        (
            "CODENESS_CONFIG_DIR",
            Some(home.path().to_string_lossy().into_owned()),
        ),
    ]);
    std::fs::write(
        home.path().join("oauth.json"),
        r#"{"access_token":"stored-token"}"#,
    )
    .expect("oauth");

    // Only the PROJECT file carries `language`; the user source has none.
    std::fs::write(
        project.path().join(".claude").join("settings.json"),
        r#"{"language":"german"}"#,
    )
    .expect("project settings");

    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert!(
        config.url.contains("language=de"),
        "a project-scoped language setting must reach the request: {}",
        config.url
    );
    // Adding a user-scope value must NOT mask the project one: legacy's
    // `getInitialSettings()` merges project OVER user, and reading only the
    // user source (the pre-fix behaviour) would now answer `fr`.
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"language":"french"}"#,
    )
    .expect("user settings");
    let config = session::SessionConfig::from_environment(home.path()).expect("config");
    assert!(
        config.url.contains("language=de"),
        "project settings outrank the user source in legacy's merge order: {}",
        config.url
    );
}

/// `voice.ts:126-145`'s `langNote` and counter write.
#[test]
fn the_enable_note_names_the_language_twice_then_stops() {
    // First enable: `lastLanguage` is absent → `langChanged`, count 0 → the
    // "Dictation language:" note, counter 1.
    let first =
        language::dictation_language_note(&language::normalize_language(Some("japanese")), 0, None);
    assert_eq!(first.note, " Dictation language: ja (/config to change).");
    let persisted = first
        .persist
        .expect("the first enable must persist the counter");
    assert_eq!(persisted.shown_count, 1);
    assert_eq!(persisted.last_language, "ja");

    // Second enable, same language: still under the cap, counter 2.
    let second = language::dictation_language_note(
        &language::normalize_language(Some("japanese")),
        1,
        Some("ja"),
    );
    assert_eq!(second.note, " Dictation language: ja (/config to change).");
    assert_eq!(
        second.persist.expect("second enable persists").shown_count,
        2
    );

    // Third enable: `LANG_HINT_MAX_SHOWS` reached, no note and no write.
    let third = language::dictation_language_note(
        &language::normalize_language(Some("japanese")),
        2,
        Some("ja"),
    );
    assert_eq!(third.note, "");
    assert_eq!(third.persist, None, "a suppressed hint must not write");

    // A different language resets the count, so the note is re-armed.
    let changed = language::dictation_language_note(
        &language::normalize_language(Some("spanish")),
        2,
        Some("ja"),
    );
    assert_eq!(changed.note, " Dictation language: es (/config to change).");
    assert_eq!(changed.persist.expect("a change persists").shown_count, 1);

    // Unsupported preference: legacy's fallback sentence, and `showHint` is
    // false because it requires `!fellBackFrom`, so the count does not move —
    // but a changed code still forces a write of the resolved one.
    let fell_back =
        language::dictation_language_note(&language::normalize_language(Some("Klingon")), 0, None);
    assert_eq!(
        fell_back.note,
        " Note: \"Klingon\" is not a supported dictation language; using English. \
         Change it via /config."
    );
    assert_eq!(
        fell_back
            .persist
            .expect("a changed code still persists even on the fallback arm")
            .shown_count,
        0,
        "the fallback arm must never count as a shown hint"
    );
}

// ─── Silent-drop replay (`useVoice.ts:241-246`, `:373-454`) ─────────────────

/// `computeLevel` (`useVoice.ts:185-197`) with legacy's 2000 divisor and sqrt
/// curve, which is what makes the `> 0.01` signal test reachable.
#[test]
fn compute_level_matches_legacys_scale_and_signal_floor() {
    // Silence: 0.0 exactly, and not signal.
    let silent = vec![0u8; 320];
    assert_eq!(capture::compute_level(&silent), 0.0);
    assert!(!capture::has_audio_signal(&silent));

    // Empty input has no level and cannot be signal.
    assert_eq!(capture::compute_level(&[]), 0.0);
    assert!(!capture::has_audio_signal(&[]));

    // Full scale (32767) saturates the curve at 1.0.
    let full_scale: Vec<u8> = (0..320).flat_map(|_| i16::MAX.to_le_bytes()).collect();
    assert!((capture::compute_level(&full_scale) - 1.0).abs() < f32::EPSILON);
    assert!(capture::has_audio_signal(&full_scale));

    // A whisper at RMS 100: 100/2000 = 0.05, sqrt = 0.2236 — signal, and
    // crucially NOT what `rms_level`'s 32768 divisor would say (0.003).
    let whisper: Vec<u8> = (0..320).flat_map(|_| 100i16.to_le_bytes()).collect();
    let level = capture::compute_level(&whisper);
    assert!((level - 0.2236).abs() < 0.001, "whisper level was {level}");
    assert!(capture::has_audio_signal(&whisper));
    assert!(
        capture::rms_level(&whisper) < capture::AUDIO_SIGNAL_THRESHOLD,
        "the two scales differ on purpose; `rms_level` must not be used for the \
         signal test"
    );
}

/// The replay buffer holds the take and re-frames it at legacy's 32,000 bytes.
#[test]
fn replay_buffer_frames_the_take_at_legacys_32k_slices() {
    let mut buffer = session::ReplayBuffer::default();
    assert!(buffer.is_empty());
    assert!(buffer.frames().is_empty(), "an empty take has no frames");

    // Exactly one slice: 10 × 3200 bytes = 32,000.
    for _ in 0..10 {
        buffer.push(&[1u8; 3_200]);
    }
    assert_eq!(buffer.chunk_count(), 10);
    assert_eq!(buffer.bytes(), session::REPLAY_SLICE);
    let frames = buffer.frames();
    assert_eq!(frames.len(), 1, "{frames:?}");
    assert_eq!(frames[0].len(), session::REPLAY_SLICE);

    // One more chunk flushes the 32,000 frame and leaves a 3,200 tail: the
    // trailing partial frame is kept so the take's last 100 ms still goes out.
    buffer.push(&[2u8; 3_200]);
    let frames = buffer.frames();
    assert_eq!(frames.len(), 2, "a partial tail frame must be sent");
    assert_eq!(frames[0].len(), session::REPLAY_SLICE);
    assert_eq!(frames[1].len(), 3_200);
    assert!(frames[1].iter().all(|byte| *byte == 2));

    // Empty chunks are dropped on the way in, so they cannot create a frame.
    let mut only_empty = session::ReplayBuffer::default();
    only_empty.push(&[]);
    assert!(only_empty.is_empty());
    assert!(only_empty.frames().is_empty());

    // The 2 MB bound is real: overflow evicts the oldest chunks, so a take
    // longer than legacy's ~60 s keeps its most recent audio in frame order.
    let mut capped = session::ReplayBuffer::default();
    let fits = session::REPLAY_BUFFER_LIMIT / session::REPLAY_SLICE;
    assert_eq!(fits, 65, "32,000-byte slices in 2 MiB");
    for index in 0..fits {
        capped.push(&vec![index as u8; session::REPLAY_SLICE]);
    }
    assert!(!capped.overflowed(), "the buffer must accept {fits} slices");
    assert_eq!(capped.bytes(), fits * session::REPLAY_SLICE);
    assert_eq!(capped.chunk_count(), fits);
    capped.push(&vec![0xEEu8; session::REPLAY_SLICE]);
    assert!(
        capped.overflowed(),
        "one chunk past the cap must evict the oldest one"
    );
    assert_eq!(
        capped.bytes(),
        fits * session::REPLAY_SLICE,
        "the cap must still hold after eviction"
    );
    assert_eq!(capped.chunk_count(), fits);
    let evicted = capped.frames();
    assert_eq!(evicted.len(), fits, "{evicted:?}");
    assert_eq!(
        evicted[0][0], 1,
        "the oldest slice (0) must be the one dropped"
    );
    assert_eq!(evicted[fits - 1][0], 0xEE, "the newest slice must be kept");

    // Eviction is whole-chunk and only as far as needed: a 20,000-byte chunk
    // does not fit the 17,152 bytes left, so exactly one 32,000-byte slice goes
    // and the rest keeps its order.
    let mut trimmed = session::ReplayBuffer::default();
    for index in 0..fits {
        trimmed.push(&vec![index as u8; session::REPLAY_SLICE]);
    }
    trimmed.push(&vec![0xEEu8; 20_000]);
    assert_eq!(trimmed.chunk_count(), fits);
    assert_eq!(
        trimmed.bytes(),
        fits * session::REPLAY_SLICE - session::REPLAY_SLICE + 20_000
    );
    let trimmed_frames = trimmed.frames();
    assert_eq!(trimmed_frames[0][0], 1, "only the first slice may go");
    assert_eq!(
        trimmed_frames[trimmed_frames.len() - 1].len(),
        20_000,
        "the trailing partial frame stays whole"
    );
}

#[test]
fn replay_buffer_splits_a_single_oversized_chunk_into_bounded_frames() {
    let mut buffer = session::ReplayBuffer::default();
    let oversized = vec![0x5Au8; session::REPLAY_SLICE * 2 + 17];
    buffer.push(&oversized);
    let frames = buffer.frames();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].len(), session::REPLAY_SLICE);
    assert_eq!(frames[1].len(), session::REPLAY_SLICE);
    assert_eq!(frames[2].len(), 17);
    assert!(
        frames
            .iter()
            .all(|frame| frame.len() <= session::REPLAY_SLICE),
        "a capture chunk must not escape the 32,000-byte replay bound"
    );
    assert_eq!(frames.iter().map(Vec::len).sum::<usize>(), oversized.len());
}

/// Legacy's seven-term trigger, with the two focus-mode terms structurally
/// false in this port.
#[test]
fn silent_drop_needs_no_transcript_signal_and_buffered_audio() {
    let mut buffer = session::ReplayBuffer::default();
    buffer.push(&[7u8; 3_200]);
    let source = stt::FinalizeSource::NoDataTimeout;

    assert!(
        session::silent_drop_detected(source, true, "", &buffer),
        "the exact legacy shape must replay"
    );
    assert!(
        session::silent_drop_detected(source, true, "   ", &buffer),
        "legacy trims before comparing, so whitespace is still empty"
    );

    // Each term alone kills the replay.
    assert!(
        !session::silent_drop_detected(
            stt::FinalizeSource::PostCloseStreamEndpoint,
            true,
            "",
            &buffer
        ),
        "only no_data_timeout counts: the server answering is not a silent drop"
    );
    assert!(
        !session::silent_drop_detected(stt::FinalizeSource::SafetyTimeout, true, "", &buffer),
        "a safety timeout is not no_data_timeout"
    );
    assert!(
        !session::silent_drop_detected(stt::FinalizeSource::WsClose, true, "", &buffer),
        "a dead socket never received the audio"
    );
    assert!(
        !session::silent_drop_detected(source, false, "", &buffer),
        "a take with no audio signal is a dead microphone, not a silent drop"
    );
    assert!(
        !session::silent_drop_detected(source, true, "hello", &buffer),
        "a transcript means the server was not dropping audio"
    );
    assert!(
        !session::silent_drop_detected(source, true, "", &session::ReplayBuffer::default()),
        "nothing buffered means nothing to replay"
    );
}

/// End to end over a loopback socket: a server that takes the audio and answers
/// nothing makes the worker redial exactly once and resend the take's bytes.
///
/// The first connection asserts it received audio and then goes silent (no
/// endpoint, no close), which is the session-sticky bug's signature. The second
/// asserts the replayed byte stream is identical, re-framed at
/// [`session::REPLAY_SLICE`], and answers — so a worker that stopped replaying,
/// replayed the wrong bytes, or dialled a third time fails on the server thread,
/// not merely on the update list.
#[test]
fn a_silent_drop_replays_the_take_on_a_fresh_socket() {
    let _serial = voice_loopback_test_lock();
    // `REPLAY_BACKOFF` is 250 ms and two finalizes are involved; the server
    // accepts both connections in one thread.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    // 12 × 100 ms frames of loud audio (half full scale, well over
    // `computeLevel`'s 0.01 floor), each 100 ms value distinct so a replay that
    // reorders or drops chunks shows up in the byte comparison.
    let chunks = 12usize;
    let samples: Vec<i16> = (0..chunks)
        .flat_map(|index| [20_000 - index as i16 * 100; 1_600])
        .collect();
    let expected: Vec<u8> = samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let server = thread::spawn(move || {
        // Connection 1: audio in, nothing out.
        let stream = accept_within(&listener, Duration::from_secs(10), "the live take");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("server read timeout");
        let mut first = tungstenite::accept(stream).expect("first handshake");
        match first.read().expect("first keepalive") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("first frame was not KeepAlive: {other:?}"),
        }
        let mut sent = Vec::new();
        loop {
            match first.read().expect("first connection frame") {
                WsMessage::Binary(bytes) => sent.extend_from_slice(&bytes),
                WsMessage::Text(text) if text.as_str() == protocol::CLOSE_STREAM_MSG => break,
                WsMessage::Text(_) => {}
                other => panic!("unexpected first-connection frame: {other:?}"),
            }
        }
        assert_eq!(sent, expected, "the live take must reach the server intact");
        // Silence: no TranscriptEndpoint, no close. The client must time out on
        // its no-data timer with no transcript.
        thread::sleep(Duration::from_millis(1_800));
        drop(first);

        // Connection 2: the replay. Same bytes, and this time an answer.
        let stream = accept_within(&listener, Duration::from_secs(10), "the replay");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("server read timeout");
        let mut second = tungstenite::accept(stream).expect("replay handshake");
        match second.read().expect("replay keepalive") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("replay first frame was not KeepAlive: {other:?}"),
        }
        let mut replayed = Vec::new();
        let mut frames = 0usize;
        loop {
            match second.read().expect("replay frame") {
                WsMessage::Binary(bytes) => {
                    frames += 1;
                    assert!(
                        bytes.len() <= session::REPLAY_SLICE,
                        "replay frame {} exceeds the 32,000-byte slice",
                        bytes.len()
                    );
                    replayed.extend_from_slice(&bytes);
                }
                WsMessage::Text(text) if text.as_str() == protocol::CLOSE_STREAM_MSG => break,
                WsMessage::Text(_) => {}
                other => panic!("unexpected replay frame: {other:?}"),
            }
        }
        assert_eq!(
            replayed, sent,
            "the replay must resend exactly the bytes the live take sent"
        );
        assert_eq!(
            frames,
            sent.len().div_ceil(session::REPLAY_SLICE),
            "38,400 bytes must be re-framed at 32,000, not at the capture frame"
        );
        second
            .send(WsMessage::text(
                r#"{"type":"TranscriptText","data":"recovered"}"#,
            ))
            .expect("replay transcript");
        second
            .send(WsMessage::text(r#"{"type":"TranscriptEndpoint"}"#))
            .expect("replay endpoint");
        thread::sleep(Duration::from_millis(100));

        // Exactly one reconnect: nothing may dial again in a window several
        // times legacy's 250 ms backoff.
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok(_) => panic!("a second reconnect dialled: the replay must happen once"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("accept probe failed: {error}"),
            }
        }
    });

    let url = protocol::stream_url(
        &format!("ws://{address}"),
        &protocol::StreamOptions {
            language: "en",
            keyterms: &[],
            nova3: false,
        },
    );
    let factory: session::CaptureFactory = Box::new(move || {
        Ok(Box::new(capture::SyntheticCapture::from_pcm(&samples))
            as Box<dyn capture::CaptureSource>)
    });
    let config = session::SessionConfig {
        url,
        token: "test-token".to_owned(),
    };
    let voice = session::VoiceSession::start(config, factory).expect("worker");
    voice.begin().expect("start");
    thread::sleep(Duration::from_millis(150));
    voice.end();
    // `finalize` waits the 1.5 s no-data window, then the 250 ms backoff, then
    // the replay's own finalize and its third-connection probe. Twenty seconds
    // is generous for a loaded host.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut updates = Vec::new();
    while std::time::Instant::now() < deadline {
        updates.extend(voice.poll());
        if updates.contains(&session::VoiceUpdate::Ended) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    server.join().expect("server thread");
    assert_eq!(
        updates,
        vec![
            session::VoiceUpdate::Interim("recovered".to_owned()),
            session::VoiceUpdate::Final("recovered".to_owned()),
            session::VoiceUpdate::Ended,
        ],
        "the replayed take's transcript must reach the caller exactly once"
    );
}

/// Control for the replay: a server that answers with a transcript is not a
/// silent drop, so the worker must not open a second socket at all.
///
/// Same audio and same `finalize` path as the replay test; the only difference
/// is a `TranscriptText` + `TranscriptEndpoint` before the no-data timer fires.
#[test]
fn a_transcribed_take_never_reconnects() {
    let _serial = voice_loopback_test_lock();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let server = thread::spawn(move || {
        let stream = accept_within(&listener, Duration::from_secs(10), "the take");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("server read timeout");
        let mut socket = tungstenite::accept(stream).expect("handshake");
        match socket.read().expect("keepalive") {
            WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
            other => panic!("first frame was not KeepAlive: {other:?}"),
        }
        let mut sent = 0usize;
        loop {
            match socket.read().expect("connection frame") {
                WsMessage::Binary(bytes) => sent += bytes.len(),
                WsMessage::Text(text) if text.as_str() == protocol::CLOSE_STREAM_MSG => break,
                WsMessage::Text(_) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert!(sent > 0, "the take must have reached the server");
        socket
            .send(WsMessage::text(
                r#"{"type":"TranscriptText","data":"hello world"}"#,
            ))
            .expect("transcript");
        socket
            .send(WsMessage::text(r#"{"type":"TranscriptEndpoint"}"#))
            .expect("endpoint");
        thread::sleep(Duration::from_millis(100));
        // Longer than the 1.5 s no-data window would take to re-fire plus the
        // 250 ms backoff, so a replay on any timer lands inside this probe.
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok(_) => panic!("a transcribed take must never reconnect"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("accept probe failed: {error}"),
            }
        }
    });

    let url = protocol::stream_url(
        &format!("ws://{address}"),
        &protocol::StreamOptions {
            language: "en",
            keyterms: &[],
            nova3: false,
        },
    );
    let factory: session::CaptureFactory = Box::new(|| {
        Ok(Box::new(capture::SyntheticCapture::from_pcm(&vec![
            16_000i16;
            (capture::RECORDING_SAMPLE_RATE
                as usize)
                / 10
        ])) as Box<dyn capture::CaptureSource>)
    });
    let config = session::SessionConfig {
        url,
        token: "test-token".to_owned(),
    };
    let voice = session::VoiceSession::start(config, factory).expect("worker");
    voice.begin().expect("start");
    thread::sleep(Duration::from_millis(150));
    voice.end();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut updates = Vec::new();
    while std::time::Instant::now() < deadline {
        updates.extend(voice.poll());
        if updates.contains(&session::VoiceUpdate::Ended) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    server.join().expect("server thread");
    assert_eq!(
        updates,
        vec![
            session::VoiceUpdate::Interim("hello world".to_owned()),
            session::VoiceUpdate::Final("hello world".to_owned()),
            session::VoiceUpdate::Ended,
        ],
        "a served transcript must be forwarded once, with no replay tail"
    );
}

/// The one-shot guarantee: a replay that is also dropped must not try again.
///
/// Both connections take the audio and answer nothing. The worker may dial
/// twice (live take + one replay) and no more, and the take still ends with no
/// transcript and no error — legacy's `silentDropRetriedRef` is what keeps this
/// bounded, and the refused replay must stay silent.
#[test]
fn a_failed_replay_never_reconnects_again() {
    let _serial = voice_loopback_test_lock();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("local address");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let server = thread::spawn(move || {
        for what in ["the live take", "the replay"] {
            let stream = accept_within(&listener, Duration::from_secs(10), what);
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("server read timeout");
            let mut socket = tungstenite::accept(stream).expect("handshake");
            match socket.read().expect("keepalive") {
                WsMessage::Text(text) => assert_eq!(text.as_str(), protocol::KEEPALIVE_MSG),
                other => panic!("first frame was not KeepAlive: {other:?}"),
            }
            loop {
                match socket.read().expect("connection frame") {
                    WsMessage::Binary(_) => {}
                    WsMessage::Text(text) if text.as_str() == protocol::CLOSE_STREAM_MSG => break,
                    WsMessage::Text(_) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            // Silence past the 1.5 s no-data window, then drop the socket so
            // the client's next attempt can be accepted.
            thread::sleep(Duration::from_millis(1_800));
            drop(socket);
        }
        // A third dial would be the infinite-retry bug; none may arrive.
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok(_) => panic!("the replay must not retry after it is dropped too"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("accept probe failed: {error}"),
            }
        }
    });

    let url = protocol::stream_url(
        &format!("ws://{address}"),
        &protocol::StreamOptions {
            language: "en",
            keyterms: &[],
            nova3: false,
        },
    );
    let factory: session::CaptureFactory = Box::new(|| {
        Ok(Box::new(capture::SyntheticCapture::from_pcm(&vec![
            16_000i16;
            (capture::RECORDING_SAMPLE_RATE
                as usize)
                / 10
        ])) as Box<dyn capture::CaptureSource>)
    });
    let config = session::SessionConfig {
        url,
        token: "test-token".to_owned(),
    };
    let voice = session::VoiceSession::start(config, factory).expect("worker");
    voice.begin().expect("start");
    thread::sleep(Duration::from_millis(150));
    voice.end();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut updates = Vec::new();
    while std::time::Instant::now() < deadline {
        updates.extend(voice.poll());
        if updates.contains(&session::VoiceUpdate::Ended) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    server.join().expect("server thread");
    assert_eq!(
        updates,
        vec![session::VoiceUpdate::Ended],
        "a doubly dropped take ends silently, with no error and no extra transcript"
    );
}

/// `language::enable_note` end to end: the hint appears, the counter it writes
/// suppresses the third show, and a `/config` change re-arms it.
///
/// Hermetic: every home is a tempdir, so the legacy global config
/// (`~/.codeness/.claude.json` under `CLAUDE_CONFIG_DIR`) is one this test owns.
#[test]
fn enable_note_persists_legacys_language_hint_counter() {
    let _serial = voice_loopback_test_lock();
    let home = tempfile::tempdir().expect("config home");
    let legacy = tempfile::tempdir().expect("legacy home");
    // Declared before `PinnedEnv` so the env/cwd lock outlives its restore.
    let _process = crate::test_support::CwdGuard::hold();
    let _env = PinnedEnv::set(&[
        (
            "CLAUDE_CONFIG_DIR",
            Some(legacy.path().to_string_lossy().into_owned()),
        ),
        (
            "CODENESS_CONFIG_DIR",
            Some(home.path().to_string_lossy().into_owned()),
        ),
    ]);
    let paths = crate::config::SettingsPaths::from_parts(
        home.path(),
        legacy.path(),
        legacy.path(),
        legacy.path().join("managed"),
    );

    // `voice.ts:137`: the note names the resolved code, with its leading space.
    assert_eq!(
        language::enable_note(&paths, Some("Japanese")),
        " Dictation language: ja (/config to change)."
    );
    // `voiceLangHintShownCount` / `voiceLangHintLastLanguage` really landed in
    // the global config, not just in the returned struct.
    let written = crate::config::load_global_config(
        &paths.legacy_global_config_file(),
        &crate::config::default_global_config(),
        &legacy.path().join("backups"),
        0,
    )
    .config;
    assert_eq!(
        written
            .get(language::LANG_HINT_COUNT_KEY)
            .and_then(serde_json::Value::as_u64),
        Some(1),
        "{written}"
    );
    assert_eq!(
        written
            .get(language::LANG_HINT_LANGUAGE_KEY)
            .and_then(serde_json::Value::as_str),
        Some("ja"),
        "{written}"
    );

    // Second enable: still shown, count 2.
    assert_eq!(
        language::enable_note(&paths, Some("Japanese")),
        " Dictation language: ja (/config to change)."
    );
    // Third: `LANG_HINT_MAX_SHOWS` reached, so the base sentence stands alone.
    assert_eq!(language::enable_note(&paths, Some("Japanese")), "");
    // A different resolved language resets the counter and speaks up again.
    assert_eq!(
        language::enable_note(&paths, Some("spanish")),
        " Dictation language: es (/config to change)."
    );
    // Unsupported input: legacy's fallback sentence, no hint counting.
    assert_eq!(
        language::enable_note(&paths, Some("Klingon")),
        " Note: \"Klingon\" is not a supported dictation language; using English. \
         Change it via /config."
    );
    // Never set: `en`, still a hint on a fresh counter.
    assert_eq!(
        language::enable_note(&paths, None),
        " Dictation language: en (/config to change)."
    );
}
