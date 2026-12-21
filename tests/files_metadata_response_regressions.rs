use super::*;
use std::{
    io::{self, Cursor, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

fn deadline() -> Instant {
    deadline_after(Duration::from_secs(10)).unwrap()
}

fn document(length: usize) -> Vec<u8> {
    let mut bytes = br#"{"id":"synthetic"}"#.to_vec();
    assert!(length >= bytes.len());
    bytes.resize(length, b' ');
    bytes
}

struct ReadSpy {
    inner: Cursor<Vec<u8>>,
    offered: Vec<usize>,
}

impl ReadSpy {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            inner: Cursor::new(bytes),
            offered: Vec::new(),
        }
    }
}

impl Read for ReadSpy {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let consumed = self.inner.position() as usize;
        let remaining = MAX_METADATA_BYTES.saturating_sub(consumed);
        assert!(bytes.len() <= remaining.saturating_add(1).min(SCRATCH_BYTES));
        self.offered.push(bytes.len());
        self.inner.read(bytes)
    }
}

#[test]
fn real_policy_limit_minus_one_exact_and_plus_one_require_eof_or_one_sentinel() {
    for length in [
        MAX_METADATA_BYTES - 1,
        MAX_METADATA_BYTES,
        MAX_METADATA_BYTES + 1,
    ] {
        let original = document(length);
        let mut reader = ReadSpy::new(original.clone());
        let result = collect(&mut reader, None, MAX_METADATA_BYTES, deadline());
        if length > MAX_METADATA_BYTES {
            assert_eq!(result.unwrap_err(), TOO_LARGE);
            assert_eq!(reader.inner.position() as usize, MAX_METADATA_BYTES + 1);
        } else {
            let bytes = result.unwrap();
            assert_eq!(bytes, original);
            assert_eq!(
                decode(&bytes, deadline()).unwrap().unwrap()["id"],
                "synthetic"
            );
            // Last read is the successful EOF, not just a parseable prefix.
            assert!(reader.offered.len() > length / SCRATCH_BYTES);
            if length == MAX_METADATA_BYTES {
                assert_eq!(reader.offered.last(), Some(&1));
            }
        }
    }
}

#[test]
fn declared_oversize_rejects_before_read_and_small_or_missing_length_is_not_trusted() {
    for declared in [MAX_METADATA_BYTES as u64 + 1, u64::MAX] {
        let mut reader = ReadSpy::new(Vec::new());
        assert_eq!(
            collect(&mut reader, Some(declared), MAX_METADATA_BYTES, deadline()).unwrap_err(),
            TOO_LARGE
        );
        assert!(reader.offered.is_empty());
    }
    for declared in [None, Some(0), Some(1), Some(MAX_METADATA_BYTES as u64)] {
        let mut reader = ReadSpy::new(document(MAX_METADATA_BYTES + 1));
        assert_eq!(
            collect(&mut reader, declared, MAX_METADATA_BYTES, deadline()).unwrap_err(),
            TOO_LARGE
        );
        assert_eq!(reader.inner.position() as usize, MAX_METADATA_BYTES + 1);
    }
}

#[test]
fn small_policy_controls_bound_each_read_and_do_not_keep_the_sentinel() {
    struct SmallReader {
        bytes: Cursor<Vec<u8>>,
        limit: usize,
        returned: usize,
        reads: usize,
    }
    impl Read for SmallReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            assert_eq!(
                out.len(),
                (self.limit - self.returned)
                    .saturating_add(1)
                    .min(SCRATCH_BYTES)
            );
            self.reads += 1;
            // Fragment even when the collector permits a larger read.
            let count = self.bytes.read(&mut out[..1])?;
            self.returned += count;
            Ok(count)
        }
    }
    for limit in [0, 1, 3, 9] {
        for extra in [0, 1] {
            let mut reader = SmallReader {
                bytes: Cursor::new(vec![b'x'; limit + extra]),
                limit,
                returned: 0,
                reads: 0,
            };
            let result = collect(&mut reader, None, limit, deadline());
            assert_eq!(reader.reads, limit + 1);
            if extra == 0 {
                assert_eq!(result.unwrap(), vec![b'x'; limit]);
            } else {
                assert_eq!(result.unwrap_err(), TOO_LARGE);
                assert_eq!(reader.returned, limit + 1);
            }
        }
    }
}

#[test]
fn generated_chunk_partitions_preserve_exact_limit_behavior() {
    struct ChunkedReader {
        bytes: Cursor<Vec<u8>>,
        chunk_size: usize,
        consumed: usize,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = output
                .len()
                .min(self.chunk_size)
                .min(self.bytes.get_ref().len().saturating_sub(self.consumed));
            let read = self.bytes.read(&mut output[..count])?;
            self.consumed += read;
            Ok(read)
        }
    }

    let limit = 64;
    for length in 0..=limit + 1 {
        let original: Vec<u8> = (0..length).map(|index| b'a' + (index % 26) as u8).collect();
        for chunk_size in 1..=16 {
            let mut reader = ChunkedReader {
                bytes: Cursor::new(original.clone()),
                chunk_size,
                consumed: 0,
            };
            let result = collect(&mut reader, None, limit, deadline());
            if length <= limit {
                assert_eq!(result.unwrap(), original);
                assert_eq!(reader.consumed, length);
            } else {
                assert_eq!(result.unwrap_err(), TOO_LARGE);
                assert_eq!(reader.consumed, limit + 1);
            }
        }
    }
}

#[test]
fn complete_prefix_is_not_success_when_the_reader_errors_at_the_final_probe() {
    struct FailAfterPrefix(Cursor<Vec<u8>>);
    impl Read for FailAfterPrefix {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.0.position() as usize == self.0.get_ref().len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "synthetic incomplete response",
                ));
            }
            self.0.read(out)
        }
    }
    for length in [32, MAX_METADATA_BYTES] {
        let mut reader = FailAfterPrefix(Cursor::new(document(length)));
        assert_eq!(
            collect(&mut reader, None, MAX_METADATA_BYTES, deadline()).unwrap_err(),
            "synthetic incomplete response"
        );
    }
}

#[test]
fn complete_value_decode_retains_original_strict_semantics_and_id_values() {
    let cases: &[&[u8]] = &[
        br#"{"id":""}"#,
        "{\"id\":\"file-保留🙂\",\"unknown\":{\"x\":[1,true,null]}}".as_bytes(),
        br#"{"id":"first","id":"last","unknown":1,"unknown":2}"#,
        br#"{"id":"first","id":17}"#,
        br#"{"id":null}"#,
        br#"{"id":7}"#,
        br#"{"unknown":"no id"}"#,
        br#"["synthetic"]"#,
        b"{\"id\":\"ok\"} \r\n\t",
        b"{\"id\":\"prefix\"}trailing garbage",
        b"{\"id\":\"prefix\",\"unknown\":\"\xff\"}",
        b"{\"id\":\"\xff\"}",
        b"{\"id\":\"prefix\"}\xff",
        br#"{"id":"unterminated"#,
        b"",
        br#"{"id":17,"id":"last-string"}"#,
    ];
    for bytes in cases {
        // Oracle is the original serde_json::from_slice<Value>, not a typed
        // struct or a duplicate caller implementation. Id extraction below is
        // only a leaf-contract assertion, NOT upload_file caller execution.
        assert_eq!(
            decode(bytes, deadline()).unwrap(),
            serde_json::from_slice::<Value>(bytes).ok()
        );
    }
    assert_eq!(decode(cases[0], deadline()).unwrap().unwrap()["id"], "");
    assert_eq!(
        decode(cases[1], deadline()).unwrap().unwrap()["id"],
        "file-保留🙂"
    );
    assert_eq!(decode(cases[2], deadline()).unwrap().unwrap()["id"], "last");
    assert!(
        decode(cases[3], deadline()).unwrap().unwrap()["id"]
            .as_str()
            .is_none()
    );
    assert!(
        decode(cases[4], deadline()).unwrap().unwrap()["id"]
            .as_str()
            .is_none()
    );
    assert!(
        decode(cases[6], deadline())
            .unwrap()
            .unwrap()
            .get("id")
            .is_none()
    );
    assert_eq!(
        decode(cases[15], deadline()).unwrap().unwrap()["id"],
        "last-string"
    );
}

#[test]
fn valid_id_prefix_cannot_hide_invalid_or_oversized_suffix() {
    let mut invalid = document(MAX_METADATA_BYTES);
    *invalid.last_mut().unwrap() = b'!';
    let bytes = collect(
        &mut Cursor::new(invalid),
        None,
        MAX_METADATA_BYTES,
        deadline(),
    )
    .unwrap();
    assert!(decode(&bytes, deadline()).unwrap().is_none());
    let mut oversized = document(MAX_METADATA_BYTES);
    oversized.extend_from_slice(b"SECRET_SYNTHETIC_SUFFIX");
    let error = collect(
        &mut Cursor::new(oversized),
        None,
        MAX_METADATA_BYTES,
        deadline(),
    )
    .unwrap_err();
    assert_eq!(error, TOO_LARGE);
    assert!(!error.contains("SECRET") && !error.contains("synthetic"));
}

#[test]
fn one_instant_deadline_rejects_expired_setup_decode_and_late_synchronous_eof() {
    let expired = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
    let mut reader = ReadSpy::new(document(32));
    assert_eq!(
        collect(&mut reader, None, MAX_METADATA_BYTES, expired).unwrap_err(),
        DEADLINE_EXCEEDED
    );
    assert!(reader.offered.is_empty());
    assert_eq!(
        decode(br#"{"id":"late"}"#, expired).unwrap_err(),
        DEADLINE_EXCEEDED
    );
    struct LateEof;
    impl Read for LateEof {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            thread::sleep(Duration::from_millis(40));
            Ok(0)
        }
    }
    assert_eq!(
        collect(
            &mut LateEof,
            None,
            MAX_METADATA_BYTES,
            deadline_after(Duration::from_millis(5)).unwrap()
        )
        .unwrap_err(),
        DEADLINE_EXCEEDED
    );
}

// NEW leaf-only loopback fixtures. Never create local files or load real
// configuration. The pre-start no-proxy guard matches the existing policy;
// an explicit no_proxy client is additional test-only isolation, not a runtime
// security/proxy change. No test here was executed by the author.
#[derive(Default)]
struct Counts {
    requests: AtomicUsize,
    chunks: AtomicUsize,
    captured: Mutex<Vec<u8>>,
    events: Mutex<Vec<WireEvent>>,
    closed: AtomicBool,
}

#[derive(Clone, Debug)]
enum WireStage {
    Headers(u16),
    Chunk { index: usize, bytes: usize },
    HoldingOpen,
    Closed,
}

#[derive(Clone, Debug)]
struct WireEvent {
    at: Instant,
    stage: WireStage,
}

impl Counts {
    fn event(&self, stage: WireStage) {
        let at = Instant::now();
        self.events.lock().unwrap().push(WireEvent { at, stage });
    }
}

struct CloseWitness(Arc<Counts>);

impl Drop for CloseWitness {
    fn drop(&mut self) {
        // Every accepted-stream exit, including write failure/unwind, must be
        // visible. An early disconnect is not a valid deadline fixture.
        self.0.closed.store(true, Ordering::SeqCst);
        self.0.event(WireStage::Closed);
    }
}

struct Plan {
    header_delay: Duration,
    headers: Vec<u8>,
    chunks: Vec<(Duration, Vec<u8>)>,
    hold_open: bool,
}

#[derive(Clone, Copy, Debug)]
enum Framing {
    Fixed,
    Chunked,
    Eof,
}

fn plan(status: u16, body: &[u8], framing: Framing) -> Plan {
    let framing_header = match framing {
        Framing::Fixed => format!("Content-Length: {}\r\n", body.len()),
        Framing::Chunked => "Transfer-Encoding: chunked\r\n".to_owned(),
        Framing::Eof => String::new(),
    };
    let headers =
        format!("HTTP/1.1 {status} Synthetic\r\n{framing_header}Connection: close\r\n\r\n")
            .into_bytes();
    let bytes = if matches!(framing, Framing::Chunked) {
        let mut encoded = Vec::new();
        for chunk in body.chunks(7901) {
            encoded.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            encoded.extend_from_slice(chunk);
            encoded.extend_from_slice(b"\r\n");
        }
        encoded.extend_from_slice(b"0\r\n\r\n");
        encoded
    } else {
        body.to_vec()
    };
    Plan {
        header_delay: Duration::ZERO,
        headers,
        chunks: vec![(Duration::ZERO, bytes)],
        hold_open: false,
    }
}

struct Server {
    url: String,
    cancel: mpsc::Sender<()>,
    counts: Arc<Counts>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn new(plan: Plan) -> Self {
        assert_eq!(
            std::env::var("NO_PROXY").ok().as_deref(),
            Some("*"),
            "start the test process with NO_PROXY=*; do not mutate parallel test environment"
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1/files", listener.local_addr().unwrap());
        let (cancel, cancelled) = mpsc::channel();
        let counts = Arc::new(Counts::default());
        let counted = Arc::clone(&counts);
        let worker = thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(6);
            let mut stream = loop {
                if cancelled.try_recv().is_ok() {
                    return;
                }
                assert!(Instant::now() < end, "bounded loopback accept deadline");
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(error) => panic!("loopback accept: {error}"),
                }
            };
            let _close = CloseWitness(Arc::clone(&counted));
            stream.set_nonblocking(false).unwrap();
            stream.set_nodelay(true).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request = read_request(&mut stream);
            *counted.captured.lock().unwrap() = request;
            counted.requests.fetch_add(1, Ordering::SeqCst);
            if cancelled.recv_timeout(plan.header_delay).is_ok() {
                return;
            }
            if stream.write_all(&plan.headers).is_err() {
                return;
            }
            if stream.flush().is_err() {
                return;
            }
            let status = std::str::from_utf8(&plan.headers)
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            counted.event(WireStage::Headers(status));
            for (index, (delay, bytes)) in plan.chunks.into_iter().enumerate() {
                if cancelled.recv_timeout(delay).is_ok() {
                    return;
                }
                if stream.write_all(&bytes).is_err() {
                    return;
                }
                if stream.flush().is_err() {
                    return;
                }
                counted.chunks.fetch_add(1, Ordering::SeqCst);
                counted.event(WireStage::Chunk {
                    index,
                    bytes: bytes.len(),
                });
            }
            if plan.hold_open {
                counted.event(WireStage::HoldingOpen);
                let _ = cancelled.recv_timeout(Duration::from_secs(4));
            }
        });
        Self {
            url,
            cancel,
            counts,
            worker: Some(worker),
        }
    }

    fn finish(&mut self) -> Duration {
        let start = Instant::now();
        let _ = self.cancel.send(());
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            let elapsed = start.elapsed();
            eprintln!("metadata leaf server join elapsed={elapsed:?}");
            if !thread::panicking() {
                result.expect("loopback worker");
            }
        }
        start.elapsed()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.finish();
    }
}

fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut scratch = [0_u8; 4096];
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        let left = end
            .checked_duration_since(Instant::now())
            .expect("bounded synthetic request read");
        assert!(!left.is_zero());
        stream.set_read_timeout(Some(left)).unwrap();
        let count = stream.read(&mut scratch).unwrap();
        assert!(count > 0, "incomplete synthetic request");
        bytes.extend_from_slice(&scratch[..count]);
        assert!(bytes.len() <= 128 * 1024);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let length = String::from_utf8_lossy(&bytes[..end])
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

fn request(url: &str) -> RequestBuilder {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5)) // longer wrapper timer; send must override it
        .build()
        .unwrap()
        .post(url)
        .header("authorization", "Bearer synthetic-metadata-token")
        .header("x-synthetic-marker", "unchanged")
        .body(b"synthetic POST\0\xff".to_vec())
}

struct Observation {
    result: Result<MetadataResponse, String>,
    request_elapsed: Duration,
    counts: Arc<Counts>,
    // Snapshot as of client return, BEFORE cancel/join can close the server.
    wire_at_return: Vec<(Duration, WireStage)>,
    server_closed_at_return: bool,
    client: Option<ClientPhases>,
}

fn observe(label: &str, plan: Plan, budget: Duration) -> Observation {
    observe_mode(label, plan, budget, Driver::SharedSender)
}

#[derive(Clone, Copy, Debug)]
enum Driver {
    SharedSender,
    BodyPhaseWitness,
}

#[derive(Default, Debug)]
struct ClientPhases {
    headers: Option<(Duration, u16)>,
    // Successful reads of actual decoded HTTP body bytes, not server writes.
    reads: Vec<(Duration, usize)>,
    eof: bool,
    send_failure: Option<String>,
    read_failure: Option<io::ErrorKind>,
}

struct ReadWitness<'a> {
    response: reqwest::blocking::Response,
    start: Instant,
    phases: &'a mut ClientPhases,
}

impl Read for ReadWitness<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let result = self.response.read(out);
        let elapsed = self.start.elapsed();
        match &result {
            Ok(0) => self.phases.eof = true,
            Ok(count) => self.phases.reads.push((elapsed, *count)),
            Err(error) => self.phases.read_failure = Some(error.kind()),
        }
        result
    }
}

// Independent phase-witness request: the frozen shared sender has no observer
// hook. This uses an actual reqwest Response plus the SAME production collector
// and decoder to directly prove received headers/read progress. It does NOT
// replace the shared-send cases, copy their collector, or claim its client
// events came from the shared sender's different request.
fn body_phase_witness(
    request: RequestBuilder,
    end: Instant,
    start: Instant,
    phases: &mut ClientPhases,
) -> Result<MetadataResponse, String> {
    let response = match request.timeout(remaining(end)?).send() {
        Ok(response) => response,
        Err(error) => {
            let message = error.to_string();
            phases.send_failure = Some(message.clone());
            return Err(message);
        }
    };
    let status = response.status().as_u16();
    phases.headers = Some((start.elapsed(), status));
    let declared = response.content_length();
    let mut reader = ReadWitness {
        response,
        start,
        phases,
    };
    let bytes = collect(&mut reader, declared, MAX_METADATA_BYTES, end)?;
    let metadata = decode(&bytes, end)?;
    remaining(end)?;
    Ok(MetadataResponse { status, metadata })
}

fn observe_mode(label: &str, plan: Plan, budget: Duration, driver: Driver) -> Observation {
    let mut server = Server::new(plan);
    let request = request(&server.url);
    let start = Instant::now();
    let end = start.checked_add(budget).unwrap();
    let mut phases = ClientPhases::default();
    let result = match driver {
        Driver::SharedSender => send(request, end),
        Driver::BodyPhaseWitness => body_phase_witness(request, end, start, &mut phases),
    };
    let returned = Instant::now();
    let request_elapsed = returned.duration_since(start);
    let server_closed_at_return = server.counts.closed.load(Ordering::SeqCst);
    let wire_at_return = server
        .counts
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.at <= returned)
        .map(|event| {
            (
                event.at.saturating_duration_since(start),
                event.stage.clone(),
            )
        })
        .collect::<Vec<_>>();
    let join_elapsed = server.finish();
    eprintln!(
        "{label} [{driver:?}]: request elapsed={request_elapsed:?}; join elapsed={join_elapsed:?}; requests={}; chunks={}; error={:?}; server_closed_at_return={server_closed_at_return}; wire_at_return={wire_at_return:?}; client_phases={phases:?}",
        server.counts.requests.load(Ordering::SeqCst),
        server.counts.chunks.load(Ordering::SeqCst),
        result.as_ref().err()
    );
    // Measurements precede assertions. These are bounded behavioral deadlines,
    // not benchmarks; future runs retain the actual timings in their test log.
    assert!(join_elapsed < Duration::from_secs(3));
    assert_eq!(server.counts.requests.load(Ordering::SeqCst), 1);
    Observation {
        result,
        request_elapsed,
        counts: Arc::clone(&server.counts),
        wire_at_return,
        server_closed_at_return,
        client: matches!(driver, Driver::BodyPhaseWitness).then_some(phases),
    }
}

fn assert_timeout_at_total_budget(observed: &Observation, budget: Duration) {
    // No generic transport/read/framing Err is accepted. Both timer and
    // post-read clock checks must reach this exact production deadline path.
    assert_eq!(
        observed.result.as_ref().unwrap_err().as_str(),
        DEADLINE_EXCEEDED
    );
    assert!(
        observed.request_elapsed >= budget.mul_f64(0.90),
        "premature failure: {:?} with budget {budget:?}",
        observed.request_elapsed
    );
    assert!(
        observed.request_elapsed < budget.mul_f64(1.35),
        "late failure (request time excludes join): {:?} with budget {budget:?}",
        observed.request_elapsed
    );
    assert!(
        observed
            .wire_at_return
            .iter()
            .any(|(_, stage)| matches!(stage, WireStage::Headers(200 | 201)))
    );
    assert!(
        !observed.server_closed_at_return,
        "accepted socket exited before the deadline result"
    );
    assert!(
        !observed
            .wire_at_return
            .iter()
            .any(|(_, stage)| matches!(stage, WireStage::Closed)),
        "server must not close/truncate the response before the deadline result"
    );
    if let Some(client) = &observed.client {
        assert!(
            client.send_failure.is_none(),
            "failure must be in body stage, not request.send"
        );
        assert!(matches!(client.headers, Some((_, 200 | 201))));
        assert!(
            !client.reads.is_empty(),
            "client must actually receive body progress"
        );
        assert!(
            !client.eof,
            "incomplete HTTP framing must not report body EOF"
        );
    }
}

fn assert_quick_success(observed: &Observation, budget: Duration, id: &str) {
    assert!(
        observed.request_elapsed <= budget.mul_f64(0.40),
        "quick control exceeds 0.4T: {:?}, T={budget:?}",
        observed.request_elapsed
    );
    let response = observed.result.as_ref().unwrap();
    assert!(matches!(response.status, 200 | 201));
    assert_eq!(response.metadata.as_ref().unwrap()["id"], id);
    if let Some(client) = &observed.client {
        assert!(matches!(client.headers, Some((_, 200 | 201))));
        assert!(client.send_failure.is_none());
        assert!(!client.reads.is_empty());
        assert!(
            client.eof,
            "quick control must complete actual HTTP framing"
        );
    }
}

fn assert_phase_progress(observed: &Observation, expected_bytes: Option<usize>) {
    assert!(
        observed
            .wire_at_return
            .iter()
            .any(|(_, stage)| matches!(stage, WireStage::Chunk { bytes, .. } if *bytes > 0))
    );
    if let Some(client) = &observed.client {
        let received: usize = client.reads.iter().map(|(_, count)| count).sum();
        assert!(received > 0);
        if let Some(expected) = expected_bytes {
            assert_eq!(
                received, expected,
                "actual decoded body bytes before timeout"
            );
        }
    }
}

fn assert_fraction_window(elapsed: Duration, budget: Duration, lower: f64, upper: f64) {
    assert!(
        elapsed >= budget.mul_f64(lower) && elapsed <= budget.mul_f64(upper),
        "phase elapsed {elapsed:?} outside [{lower}T,{upper}T], T={budget:?}"
    );
}

#[test]
fn loopback_200_201_fixed_chunked_eof_enforce_exact_real_cap() {
    for status in [200, 201] {
        for framing in [Framing::Fixed, Framing::Chunked, Framing::Eof] {
            for length in [
                MAX_METADATA_BYTES - 1,
                MAX_METADATA_BYTES,
                MAX_METADATA_BYTES + 1,
            ] {
                let observed = observe(
                    &format!("boundary {status} {framing:?} {length}"),
                    plan(status, &document(length), framing),
                    Duration::from_secs(3),
                );
                if length > MAX_METADATA_BYTES {
                    assert_eq!(observed.result.unwrap_err(), TOO_LARGE);
                } else {
                    let response = observed.result.unwrap();
                    assert_eq!(response.status, status);
                    assert_eq!(response.metadata.unwrap()["id"], "synthetic");
                }
            }
        }
    }
}

#[test]
fn loopback_declared_oversize_withheld_body_is_rejected_without_waiting_for_body() {
    let plan = Plan {
        header_delay: Duration::ZERO,
        headers:
            b"HTTP/1.1 201 Synthetic\r\nContent-Length: 8589934592\r\nConnection: close\r\n\r\n"
                .to_vec(),
        chunks: Vec::new(),
        hold_open: true,
    };
    let observed = observe(
        "oversized header / withheld body",
        plan,
        Duration::from_secs(2),
    );
    assert_eq!(observed.result.unwrap_err(), TOO_LARGE);
    assert_eq!(observed.counts.chunks.load(Ordering::SeqCst), 0);
}

#[test]
fn loopback_unused_status_does_not_consume_missing_bad_or_oversized_body() {
    for status in [202, 204, 400, 401, 403, 404, 413, 429, 500, 503] {
        for bad_chunk in [false, true] {
            let mut response = plan(status, b"not valid metadata", Framing::Chunked);
            if bad_chunk {
                response.chunks = vec![(Duration::ZERO, b"bad-chunk\r\n".to_vec())];
            } else {
                response.headers = format!("HTTP/1.1 {status} Synthetic\r\nContent-Length: 8589934592\r\nConnection: close\r\n\r\n").into_bytes();
                response.chunks.clear();
                response.hold_open = true;
            }
            let observed = observe("unused status", response, Duration::from_secs(2));
            let result = observed.result.unwrap();
            assert_eq!(result.status, status);
            assert!(result.metadata.is_none());
        }
    }
}

#[test]
fn loopback_complete_metadata_retains_value_semantics_and_strict_utf8() {
    let cases: &[&[u8]] = &[
        br#"{"id":""}"#,
        "{\"id\":\"保留🙂\",\"unknown\":{\"keep\":true}}".as_bytes(),
        br#"{"id":"first","id":"last"}"#,
        br#"{"no_id":true}"#,
        br#"{"id":17}"#,
        b"{\"id\":\"prefix\"}invalid suffix",
        b"{\"id\":\"prefix\",\"unknown\":\"\xff\"}",
        b"{\"id\":\"\xff\"}",
    ];
    for status in [200, 201] {
        for bytes in cases {
            let observed = observe(
                "complete metadata",
                plan(status, bytes, Framing::Fixed),
                Duration::from_secs(2),
            );
            let response = observed.result.unwrap();
            assert_eq!(response.status, status);
            assert_eq!(
                response.metadata,
                serde_json::from_slice::<Value>(bytes).ok()
            );
            let captured = observed.counts.captured.lock().unwrap();
            assert!(captured.starts_with(b"POST /v1/files HTTP/1.1\r\n"));
            assert!(captured.ends_with(b"synthetic POST\0\xff"));
            assert!(
                String::from_utf8_lossy(&captured).contains("x-synthetic-marker: unchanged\r\n")
            );
        }
    }
}

#[test]
fn loopback_read_failure_never_accepts_a_complete_json_prefix() {
    for framing in [Framing::Fixed, Framing::Chunked] {
        let mut response = plan(200, br#"{"id":"early"}"#, framing);
        match framing {
            Framing::Fixed => {
                response.headers =
                    b"HTTP/1.1 200 Synthetic\r\nContent-Length: 999\r\nConnection: close\r\n\r\n"
                        .to_vec()
            }
            Framing::Chunked => {
                response.chunks = vec![(
                    Duration::ZERO,
                    b"e\r\n{\"id\":\"early\"}\r\ninvalid-next-chunk\r\n".to_vec(),
                )]
            }
            Framing::Eof => unreachable!(),
        }
        let observed = observe(
            "prefix then body read failure",
            response,
            Duration::from_secs(2),
        );
        // Deliberate malformed/truncated framing remains a different oracle
        // from the held-open deadline cases below; do not relabel it timeout.
        assert_ne!(observed.result.unwrap_err(), DEADLINE_EXCEEDED);
    }
}

#[test]
fn loopback_exact_cap_must_wait_for_actual_eof_not_just_complete_json() {
    let budget = Duration::from_millis(600);
    for framing in [Framing::Eof, Framing::Chunked] {
        for driver in [Driver::SharedSender, Driver::BodyPhaseWitness] {
            let control = observe_mode(
                "exact-cap completed EOF control",
                plan(201, &document(MAX_METADATA_BYTES), framing),
                budget,
                driver,
            );
            assert_quick_success(&control, budget, "synthetic");
            let mut response = plan(201, &document(MAX_METADATA_BYTES), framing);
            if matches!(framing, Framing::Chunked) {
                let bytes = &mut response.chunks[0].1;
                assert!(bytes.ends_with(b"0\r\n\r\n"));
                bytes.truncate(bytes.len() - 5); // valid chunks, missing terminal zero chunk
            }
            response.hold_open = true; // EOF framing must NOT get socket EOF
            let observed = observe_mode("exact cap without protocol EOF", response, budget, driver);
            assert_timeout_at_total_budget(&observed, budget);
            assert_phase_progress(&observed, Some(MAX_METADATA_BYTES));
            assert!(
                observed
                    .wire_at_return
                    .iter()
                    .any(|(_, stage)| matches!(stage, WireStage::HoldingOpen))
            );
        }
    }
}

fn drip(interval: Duration) -> Plan {
    let mut response = plan(200, b"", Framing::Eof);
    response.chunks = vec![(Duration::ZERO, br#"{"id":"drip"}"#.to_vec())];
    response
        .chunks
        .extend((0..20).map(|_| (interval, vec![b' '])));
    response
}

#[test]
fn loopback_slow_drip_makes_progress_but_cannot_refresh_the_attempt_deadline() {
    for driver in [Driver::SharedSender, Driver::BodyPhaseWitness] {
        // Retain the original 80 ms / 600 ms drip, but strengthen its oracle.
        let budget = Duration::from_millis(600);
        // Keep the same complete JSON plus trailing whitespace, but do not
        // spend twenty Windows timer-resolution waits in the quick control.
        // The 80 ms progressive drip below is the deadline stress case.
        let mut quick_body = br#"{"id":"drip"}"#.to_vec();
        quick_body.extend_from_slice(&[b' '; 20]);
        let control = observe_mode(
            "single-write quick EOF control for the original drip",
            plan(200, &quick_body, Framing::Eof),
            budget,
            driver,
        );
        assert_quick_success(&control, budget, "drip");
        if let Some(client) = &control.client {
            let received: usize = client.reads.iter().map(|(_, count)| count).sum();
            assert_eq!(received, quick_body.len(), "quick control body bytes");
        }
        let slow = observe_mode(
            "original progressive drip",
            drip(Duration::from_millis(80)),
            budget,
            driver,
        );
        assert_timeout_at_total_budget(&slow, budget);
        assert_phase_progress(&slow, None);
        assert!(
            slow.wire_at_return
                .iter()
                .filter(|(_, stage)| matches!(stage, WireStage::Chunk { .. }))
                .count()
                >= 2
        );

        // New exact geometry: initial JSON, then progress at 0.2T, 0.4T,
        // 0.6T, 0.8T, then a still-open EOF-framed body until TOTAL T expires.
        // Both plans send the same complete JSON plus exactly four spaces.
        let budget = Duration::from_secs(2);
        let progress_plan = |interval: Duration, hold_open| {
            let mut response = plan(200, b"", Framing::Eof);
            response.chunks = vec![(Duration::ZERO, br#"{"id":"drip"}"#.to_vec())];
            response
                .chunks
                .extend((0..4).map(|_| (interval, vec![b' '])));
            response.hold_open = hold_open;
            response
        };
        let quick = observe_mode(
            "0.8T payload quick EOF control",
            progress_plan(Duration::from_millis(2), false),
            budget,
            driver,
        );
        assert_quick_success(&quick, budget, "drip");
        let stalled = observe_mode(
            "last progress 0.8T then stall",
            progress_plan(budget.mul_f64(0.2), true),
            budget,
            driver,
        );
        assert_timeout_at_total_budget(&stalled, budget);
        assert_phase_progress(&stalled, Some(br#"{"id":"drip"}"#.len() + 4));
        let chunks: Vec<_> = stalled
            .wire_at_return
            .iter()
            .filter_map(|(at, stage)| {
                if let WireStage::Chunk { index, .. } = stage {
                    Some((*at, *index))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(chunks.len(), 5, "all progress writes must precede timeout");
        assert_eq!(chunks.last().unwrap().1, 4);
        assert_fraction_window(chunks.last().unwrap().0, budget, 0.75, 0.90);
        assert!(
            stalled
                .wire_at_return
                .iter()
                .any(|(_, stage)| matches!(stage, WireStage::HoldingOpen))
        );
        if let Some(client) = &stalled.client {
            assert_fraction_window(client.headers.unwrap().0, budget, 0.0, 0.20);
            // Actual client read receipt, independently witnessed; not merely
            // a successful TCP server write or time spent in worker join.
            assert_fraction_window(client.reads.last().unwrap().0, budget, 0.75, 0.90);
        }
    }
}

#[test]
fn loopback_header_and_body_delays_share_one_deadline_with_a_quick_control() {
    let budget = Duration::from_millis(1000);
    let body = br#"{"id":"shared"}"#;
    let delayed_plan = |header_delay: Duration, final_body_delay: Duration| {
        let mut response = plan(200, body, Framing::Fixed);
        response.header_delay = header_delay;
        response.chunks = vec![
            (Duration::ZERO, body[..7].to_vec()),
            (final_body_delay, body[7..].to_vec()),
        ];
        response
    };
    for driver in [Driver::SharedSender, Driver::BodyPhaseWitness] {
        let quick = observe_mode(
            "same headers/body quick control",
            delayed_plan(Duration::from_millis(10), Duration::from_millis(10)),
            budget,
            driver,
        );
        assert_quick_success(&quick, budget, "shared");
        // Keep the original 0.6T header coordinate and add required 0.8T.
        // Each gets real headers + a partial body before T, with the remaining
        // valid bytes scheduled 0.9T later. A header-reset timer would be late.
        for header_fraction in [0.6, 0.8] {
            let observed = observe_mode(
                "delayed headers then body-stage timeout",
                delayed_plan(budget.mul_f64(header_fraction), budget.mul_f64(0.9)),
                budget,
                driver,
            );
            assert_timeout_at_total_budget(&observed, budget);
            assert_phase_progress(&observed, Some(7));
            let headers: Vec<_> = observed
                .wire_at_return
                .iter()
                .filter_map(|(at, stage)| {
                    if matches!(stage, WireStage::Headers(200)) {
                        Some(*at)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(headers.len(), 1);
            assert_fraction_window(
                headers[0],
                budget,
                header_fraction - 0.05,
                header_fraction + 0.10,
            );
            let chunks: Vec<_> = observed
                .wire_at_return
                .iter()
                .filter_map(|(at, stage)| {
                    if let WireStage::Chunk { index, bytes } = stage {
                        Some((*at, *index, *bytes))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(chunks.len(), 1, "only the body prefix can arrive within T");
            assert_eq!((chunks[0].1, chunks[0].2), (0, 7));
            if let Some(client) = &observed.client {
                assert_fraction_window(
                    client.headers.unwrap().0,
                    budget,
                    header_fraction - 0.05,
                    header_fraction + 0.10,
                );
                assert_fraction_window(
                    client.reads.last().unwrap().0,
                    budget,
                    header_fraction - 0.05,
                    header_fraction + 0.10,
                );
                assert!(
                    client.read_failure.is_some(),
                    "body read must fail, not request.send"
                );
            }
        }
    }
}

#[test]
fn loopback_request_timeout_interrupts_a_read_with_longer_wrapper_timeout() {
    let budget = Duration::from_millis(500);
    let body = br#"{"id":"never within budget"}"#;
    for driver in [Driver::SharedSender, Driver::BodyPhaseWitness] {
        let response_plan = |delay| {
            let mut response = plan(201, body, Framing::Fixed);
            response.chunks = vec![
                (Duration::ZERO, body[..7].to_vec()),
                (delay, body[7..].to_vec()),
            ];
            response
        };
        let quick = observe_mode(
            "stalled-read payload quick control",
            response_plan(Duration::from_millis(2)),
            budget,
            driver,
        );
        assert_quick_success(&quick, budget, "never within budget");
        let observed = observe_mode(
            "request timer interrupts actual body read",
            response_plan(Duration::from_secs(2)),
            budget,
            driver,
        );
        assert_timeout_at_total_budget(&observed, budget);
        assert_phase_progress(&observed, Some(7));
        if let Some(client) = &observed.client {
            assert_fraction_window(client.headers.unwrap().0, budget, 0.0, 0.20);
            assert!(client.read_failure.is_some());
        }
        // The wrapper is 5 s and a bare Read+Instant check would return only
        // after the delayed 2 s bytes. The total-T upper bound excludes that.
    }
}

#[test]
fn loopback_expired_preparation_budget_sends_no_request() {
    let mut server = Server::new(plan(200, br#"{"id":"not requested"}"#, Framing::Fixed));
    let prepared = request(&server.url);
    let start = Instant::now();
    let result = send(
        prepared,
        start.checked_sub(Duration::from_millis(1)).unwrap(),
    );
    let elapsed = start.elapsed();
    let joined = server.finish();
    eprintln!("expired setup: request elapsed={elapsed:?}, join elapsed={joined:?}");
    assert_eq!(result.unwrap_err(), DEADLINE_EXCEEDED);
    assert_eq!(server.counts.requests.load(Ordering::SeqCst), 0);
    assert!(joined < Duration::from_secs(3));
}
