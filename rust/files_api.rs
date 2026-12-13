#[allow(dead_code)]
// Port of `src/services/api/filesApi.ts` (download + upload halves) plus the
// `--file` startup consumer from `src/main.tsx:1311-1335`.
//
// The consumer is not wired into the Rust CLI yet, so every item here is
// currently unreachable from `main.rs`; the module is registered only so the
// crate type-checks it.
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

// `filesApi.ts:27-28`
/// Files API is in beta. `oauth-2025-04-20` enables Bearer OAuth on public-api
/// routes (`auth.py`: "oauth_auth" not in beta_versions → 404).
pub const FILES_API_BETA_HEADER: &str = "files-api-2025-04-14,oauth-2025-04-20";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// `filesApi.ts:36`
pub const DEFAULT_API_BASE_URL: &str = "https://api.anthropic.com";

// `filesApi.ts:80-82`
pub const MAX_RETRIES: u32 = 3;
pub const BASE_DELAY_MS: u64 = 500;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_FILE_SIZE_BYTES: u64 = 500 * 1024 * 1024;

// `filesApi.ts:270`
pub const DEFAULT_CONCURRENCY: usize = 5;

/// Per-request timeout (`filesApi.ts:152`, 60s for large files).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Per-request timeout (`filesApi.ts:466`, 120s for uploads).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

// `main.tsx:1318`
pub const SESSION_TOKEN_REQUIRED_MESSAGE: &str = "Error: Session token required for file downloads. CLAUDE_CODE_SESSION_ACCESS_TOKEN must be set.";
/// `process.exit(1)` at `main.tsx:1319`.
pub const EXIT_CODE_FAILURE: i32 = 1;

/// `filesApi.ts:52-55`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSpec {
    pub file_id: String,
    pub relative_path: String,
}

/// `filesApi.ts:60-67`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesApiConfig {
    /// OAuth token for authentication (from the session JWT).
    pub oauth_token: String,
    /// Base URL for the API (legacy `baseUrl?`).
    pub base_url: Option<String>,
    /// Session ID for creating session-specific directories.
    pub session_id: String,
}

/// `filesApi.ts:72-78`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadResult {
    pub file_id: String,
    pub path: String,
    pub success: bool,
    pub error: Option<String>,
    pub bytes_written: Option<u64>,
}

/// `filesApi.ts:354-365` — the upload result discriminated union. The success
/// arm carries the API file id and byte size; the failure arm carries the
/// legacy error message.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum UploadResult {
    Success {
        path: String,
        file_id: String,
        size: u64,
    },
    Failure {
        path: String,
        error: String,
    },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl UploadResult {
    /// The relative path this result reports, mirroring legacy `UploadResult.path`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn path(&self) -> &str {
        match self {
            UploadResult::Success { path, .. } => path,
            UploadResult::Failure { path, .. } => path,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, UploadResult::Success { .. })
    }
}

/// One file handed to [`upload_session_files`]. The struct field `path`
/// is the local absolute path to read; `relative_path` is the name sent as
/// the multipart filename (`path.basename(relativePath)`, `filesApi.ts:427`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UploadSpec {
    pub path: String,
    pub relative_path: String,
}

/// Legacy throws plain `Error`s with these messages; keeping the message as the
/// only payload makes the non-retriable paths separable from retry outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesApiError {
    pub message: String,
}

impl FilesApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for FilesApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for FilesApiError {}

/// `filesApi.ts:87`
#[derive(Debug)]
enum RetryOutcome<T> {
    Done(T),
    Retry(Option<String>),
}

/// `filesApi.ts:80-81` with the delay injectable so tests can pin the schedule.
#[derive(Debug, Clone)]
struct DownloadRetryPolicy {
    max_retries: u32,
    base_delay: Duration,
}

impl Default for DownloadRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: MAX_RETRIES,
            base_delay: Duration::from_millis(BASE_DELAY_MS),
        }
    }
}

impl DownloadRetryPolicy {
    /// `filesApi.ts:116` — `BASE_DELAY_MS * 2^(attempt - 1)`.
    fn delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(31);
        self.base_delay.saturating_mul(1u32 << shift)
    }
}

/// `retryWithBackoff` (`filesApi.ts:97-123`) with an injected sleeper.
///
/// `attempt_fn` returns `Ok(Done(..))` on success, `Ok(Retry(err))` for a
/// retriable failure, and `Err(..)` to throw immediately (legacy's non-retriable
/// `throw` inside the attempt callback).
fn retry_with_backoff_with<T, F>(
    operation: &str,
    policy: &DownloadRetryPolicy,
    sleep: &dyn Fn(Duration),
    mut attempt_fn: F,
) -> Result<T, FilesApiError>
where
    F: FnMut(u32) -> Result<RetryOutcome<T>, FilesApiError>,
{
    let mut last_error = String::new();

    for attempt in 1..=policy.max_retries {
        match attempt_fn(attempt)? {
            RetryOutcome::Done(value) => return Ok(value),
            RetryOutcome::Retry(error) => {
                last_error = error.unwrap_or_else(|| "the request did not succeed".to_owned());
            }
        }

        if attempt < policy.max_retries {
            sleep(policy.delay(attempt));
        }
    }

    Err(FilesApiError::new(format!(
        "{operation} failed: {last_error} (after {} attempts; check your network connection and API base URL, or run 'codeness auth status' to verify credentials)",
        policy.max_retries
    )))
}

fn retry_with_backoff<T, F>(
    operation: &str,
    policy: &DownloadRetryPolicy,
    attempt_fn: F,
) -> Result<T, FilesApiError>
where
    F: FnMut(u32) -> Result<RetryOutcome<T>, FilesApiError>,
{
    retry_with_backoff_with(operation, policy, &std::thread::sleep, attempt_fn)
}

/// `getDefaultApiBaseUrl` (`filesApi.ts:32-38`) without touching the process
/// environment. JavaScript `||` treats the empty string as absent.
pub fn default_api_base_url(
    anthropic_base_url: Option<&str>,
    code_api_base_url: Option<&str>,
) -> String {
    anthropic_base_url
        .filter(|value| !value.is_empty())
        .or_else(|| code_api_base_url.filter(|value| !value.is_empty()))
        .unwrap_or(DEFAULT_API_BASE_URL)
        .to_owned()
}

/// Environment-reading wrapper around [`default_api_base_url`].
pub fn get_default_api_base_url() -> String {
    let anthropic = std::env::var("ANTHROPIC_BASE_URL").ok();
    let code_api = std::env::var("CLAUDE_CODE_API_BASE_URL").ok();
    default_api_base_url(anthropic.as_deref(), code_api.as_deref())
}

/// `const baseUrl = config.baseUrl || getDefaultApiBaseUrl()` (`filesApi.ts:136`).
/// Exposed for tests: an empty configured base is falsy in legacy.
pub fn resolve_api_base_url(config_base_url: Option<&str>, default_base_url: &str) -> String {
    config_base_url
        .filter(|value| !value.is_empty())
        .unwrap_or(default_base_url)
        .to_owned()
}

/// `filesApi.ts:139-143` — exact header names and values for the content GET.
pub fn files_api_headers(oauth_token: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_owned(), format!("Bearer {oauth_token}")),
        ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
        (
            "anthropic-beta".to_owned(),
            FILES_API_BETA_HEADER.to_owned(),
        ),
    ]
}

struct HttpOutcome {
    status: u16,
    bytes: Vec<u8>,
}

/// The blocking reqwest request used by this crate's HTTP ports (`api.rs`,
/// `bridge_api.rs`). Transport and body-read failures are surfaced as strings
/// so they can become retriable outcomes, exactly like axios errors.
fn http_get(
    url: &str,
    headers: &[(String, String)],
    timeout: Duration,
) -> Result<HttpOutcome, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    // Only 200 is consumed by the download caller. Preserve every other
    // status before an unused error body can fail, stall or grow unbounded.
    if status != 200 {
        return Ok(HttpOutcome {
            status,
            bytes: Vec::new(),
        });
    }
    let bytes = response
        .bytes()
        .map_err(|error| error.to_string())?
        .to_vec();
    Ok(HttpOutcome { status, bytes })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn http_post(
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout: Duration,
) -> Result<HttpOutcome, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.post(url).body(body);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    // Only these upload responses contain metadata the caller consumes.
    if status != 200 && status != 201 {
        return Ok(HttpOutcome {
            status,
            bytes: Vec::new(),
        });
    }
    let bytes = response
        .bytes()
        .map_err(|error| error.to_string())?
        .to_vec();
    Ok(HttpOutcome { status, bytes })
}

fn download_file_with_policy(
    file_id: &str,
    config: &FilesApiConfig,
    policy: &DownloadRetryPolicy,
) -> Result<Vec<u8>, FilesApiError> {
    let base_url = resolve_api_base_url(config.base_url.as_deref(), &get_default_api_base_url());
    let url = format!("{base_url}/v1/files/{file_id}/content");
    let headers = files_api_headers(&config.oauth_token);
    let operation = format!("Download file {file_id}");

    retry_with_backoff(&operation, policy, |_attempt| {
        match http_get(&url, &headers, DOWNLOAD_TIMEOUT) {
            Ok(outcome) if outcome.status == 200 => Ok(RetryOutcome::Done(outcome.bytes)),
            // Non-retriable errors — throw immediately (`filesApi.ts:161-170`).
            Ok(outcome) if outcome.status == 404 => {
                Err(FilesApiError::new(format!("File not found: {file_id}")))
            }
            Ok(outcome) if outcome.status == 401 => Err(FilesApiError::new(
                "Authentication failed: invalid or missing API key. Run 'codeness auth login' to authenticate, or set the ANTHROPIC_API_KEY environment variable.",
            )),
            Ok(outcome) if outcome.status == 403 => Err(FilesApiError::new(format!(
                "Access denied to file: {file_id}"
            ))),
            // `validateStatus: status < 500` (`filesApi.ts:153`) makes axios
            // reject 5xx with its own message; 4xx below 500 resolves and takes
            // the `status ${status}` branch (`filesApi.ts:172`).
            Ok(outcome) if outcome.status >= 500 => Ok(RetryOutcome::Retry(Some(format!(
                "server error (HTTP {}): the API is temporarily unavailable",
                outcome.status
            )))),
            Ok(outcome) => Ok(RetryOutcome::Retry(Some(format!(
                "unexpected response (HTTP {})",
                outcome.status
            )))),
            Err(error) => Ok(RetryOutcome::Retry(Some(error))),
        }
    })
}

/// `downloadFile` (`filesApi.ts:132-180`).
pub fn download_file(file_id: &str, config: &FilesApiConfig) -> Result<Vec<u8>, FilesApiError> {
    download_file_with_policy(file_id, config, &DownloadRetryPolicy::default())
}

/// `randomUUID()` boundary for the multipart body (`filesApi.ts:425-426`):
/// `----FormBoundary<uuid>`. Node v4 UUID text uses `getrandom::fill` here,
/// the same seam `bridge_repl.rs` uses for its UUIDs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn upload_boundary() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("getrandom");
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10xx
    format!(
        "----FormBoundary{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Human-readable size in `fileSize > MAX_FILE_SIZE_BYTES` errors
/// (`filesApi.ts:420`): the byte counts are exact integers, never rounded.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn file_too_large_message(actual: usize) -> String {
    format!(
        "File exceeds maximum size of {} bytes (actual: {})",
        MAX_FILE_SIZE_BYTES, actual
    )
}

/// Basename following `path.basename(relativePath)` (`filesApi.ts:427`): the
/// trailing run after the last platform separator. `relativePath` uses `/`
/// in legacy specs on every platform, so split on both separators.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn basename(relative_path: &str) -> &str {
    relative_path
        .rsplit(|c: char| c == '/' || c == '\\')
        .next()
        .unwrap_or(relative_path)
}

/// Multipart body builder mirroring `filesApi.ts:425-455` byte-for-byte, so
/// the wire shape (part order, header order, CRLF placement) is pinned by
/// the loopback mock. Returns `(body, boundary)` for the Content-Type header.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_multipart_body(content: &[u8], relative_path: &str, boundary: &str) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::new();
    let filename = basename(relative_path);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(content);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn upload_file_with_policy(
    file_path: &str,
    relative_path: &str,
    config: &FilesApiConfig,
    policy: &DownloadRetryPolicy,
) -> UploadResult {
    // Read outside the retry loop (`filesApi.ts:395-409`): not a network op.
    // A caller-supplied path that fails to read is a `file_read` failure
    // result, not a throw.
    let content = match std::fs::read(file_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return UploadResult::Failure {
                path: relative_path.to_owned(),
                error: error.to_string(),
            };
        }
    };
    let file_size = content.len();

    // Size check after the read, never before (`filesApi.ts:411-423`).
    if file_size as u64 > MAX_FILE_SIZE_BYTES {
        return UploadResult::Failure {
            path: relative_path.to_owned(),
            error: file_too_large_message(file_size),
        };
    }

    let boundary = upload_boundary();
    let body = build_multipart_body(&content, relative_path, &boundary);
    let base_url = resolve_api_base_url(config.base_url.as_deref(), &get_default_api_base_url());
    let url = format!("{base_url}/v1/files");
    let mut headers = files_api_headers(&config.oauth_token);
    headers.push((
        "Content-Type".to_owned(),
        format!("multipart/form-data; boundary={boundary}"),
    ));
    headers.push(("Content-Length".to_owned(), body.len().to_string()));
    let operation = format!("Upload file {relative_path}");
    // The retry closure borrows only `headers`/`url`/`body`; the success
    // value it builds must not capture `relative_path` by move, or the
    // post-retry path would read a partially moved binding (E0382).
    let rel_owned = relative_path.to_owned();
    let rel_for_success = rel_owned.clone();

    match retry_with_backoff(&operation, policy, |_attempt| {
        match http_post(&url, &headers, body.clone(), UPLOAD_TIMEOUT) {
            Ok(outcome) if outcome.status == 200 || outcome.status == 201 => {
                let file_id: Option<String> =
                    serde_json::from_slice::<serde_json::Value>(&outcome.bytes)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("id")
                                .and_then(|id| id.as_str())
                                .map(str::to_owned)
                        });
                match file_id {
                    Some(file_id) => Ok(RetryOutcome::Done(UploadResult::Success {
                        path: rel_for_success.clone(),
                        file_id,
                        size: file_size as u64,
                    })),
                    None => Ok(RetryOutcome::Retry(Some(
                        "Upload succeeded but no file ID returned".to_owned(),
                    ))),
                }
            }
            // Non-retriable — legacy throws `UploadNonRetriableError` and
            // returns a failure result without retrying.
            Ok(outcome) if outcome.status == 401 => Err(FilesApiError::new(
                "Authentication failed: invalid or missing API key. Run 'codeness auth login' to authenticate, or set the ANTHROPIC_API_KEY environment variable.",
            )),
            Ok(outcome) if outcome.status == 403 => {
                Err(FilesApiError::new("Access denied for upload"))
            }
            Ok(outcome) if outcome.status == 413 => {
                Err(FilesApiError::new("File too large for upload"))
            }
            Ok(outcome) if outcome.status >= 500 => Ok(RetryOutcome::Retry(Some(format!(
                "server error (HTTP {}): the API is temporarily unavailable",
                outcome.status
            )))),
            Ok(outcome) => Ok(RetryOutcome::Retry(Some(format!(
                "unexpected response (HTTP {})",
                outcome.status
            )))),
            Err(error) => Ok(RetryOutcome::Retry(Some(error))),
        }
    }) {
        Ok(result) => result,
        Err(error) => UploadResult::Failure {
            path: relative_path.to_owned(),
            error: error.message,
        },
    }
}

/// `uploadFile` (`filesApi.ts:378-552`, BYOC mode). Failures are returned as
/// `UploadResult::Failure`, never thrown; only a `getrandom` failure panics
/// on boundary generation, matching legacy `crypto.randomUUID()` always
/// succeeding.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn upload_file(file_path: &str, relative_path: &str, config: &FilesApiConfig) -> UploadResult {
    upload_file_with_policy(
        file_path,
        relative_path,
        config,
        &DownloadRetryPolicy::default(),
    )
}

/// `uploadSessionFiles` (`filesApi.ts:570-593`): parallel upload reusing the
/// `filesApi.ts:280-307` worker pool; results in input order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn upload_session_files(
    files: &[UploadSpec],
    config: &FilesApiConfig,
    concurrency: usize,
) -> Vec<UploadResult> {
    if files.is_empty() {
        return Vec::new();
    }

    let worker_count = concurrency.max(1).min(files.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<UploadResult>>> = Mutex::new(vec![None; files.len()]);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= files.len() {
                        break;
                    }
                    let spec = &files[index];
                    let result = upload_file(&spec.path, &spec.relative_path, config);
                    results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())[index] = Some(result);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|result| result.expect("every scheduled file has a result"))
        .collect()
}

fn is_separator(character: char) -> bool {
    character == '/' || (cfg!(windows) && character == '\\')
}

fn is_sep_byte(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

const SEP: char = std::path::MAIN_SEPARATOR;

fn split_root(input: &str) -> (String, &str) {
    let bytes = input.as_bytes();
    if bytes.len() >= 2 && is_sep_byte(bytes[0]) && is_sep_byte(bytes[1]) {
        let mut index = 2;
        while index < bytes.len() && !is_sep_byte(bytes[index]) {
            index += 1;
        }
        if index >= bytes.len() {
            return (format!("\\\\{}\\", &input[2..]), "");
        }
        let server_end = index;
        index += 1;
        while index < bytes.len() && !is_sep_byte(bytes[index]) {
            index += 1;
        }
        let share_end = index;
        let rest_start = if index < bytes.len() {
            index + 1
        } else {
            index
        };
        let root = format!(
            "\\\\{}\\{}\\",
            &input[2..server_end],
            &input[server_end + 1..share_end]
        );
        return (root, &input[rest_start..]);
    }
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let root = format!("{}:\\", &input[..1]);
        let rest_start = if bytes.len() >= 3 && is_sep_byte(bytes[2]) {
            3
        } else {
            2
        };
        return (root, &input[rest_start..]);
    }
    if !bytes.is_empty() && is_sep_byte(bytes[0]) {
        return ("\\".to_owned(), &input[1..]);
    }
    (String::new(), input)
}

/// Lexical `path.normalize` (`filesApi.ts:192`): collapse `.` / empty segments,
/// resolve `..` lexically, clamp `..` at a root, and use the platform separator.
pub fn normalize_path(input: &str) -> String {
    let (root, rest) = split_root(input);
    let mut segments: Vec<&str> = Vec::new();

    for segment in rest.split(is_separator) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            match segments.last() {
                Some(last) if *last != ".." => {
                    segments.pop();
                }
                _ => {
                    if root.is_empty() {
                        segments.push(segment);
                    }
                    // At a root, `..` is dropped (Node's normalize behaviour).
                }
            }
        } else {
            segments.push(segment);
        }
    }

    if segments.is_empty() {
        if root.is_empty() {
            ".".to_owned()
        } else {
            root
        }
    } else {
        let mut result = root;
        result.push_str(&segments.join(&SEP.to_string()));
        result
    }
}

/// `path.join`, whose later absolute segment does NOT reset the result (unlike
/// `path.resolve`). Concatenate then normalize.
fn join_paths(base: &str, extra: &str) -> String {
    let mut combined = String::from(base);
    if !combined.is_empty() && !combined.ends_with(is_separator) {
        combined.push(SEP);
    }
    combined.push_str(extra);
    normalize_path(&combined)
}

/// `buildDownloadPath` (`filesApi.ts:187-210`).
///
/// The guard is `normalized.startsWith('..')`, a raw prefix test: it rejects
/// `../x`, `sub/../../x`, and also names like `..foo`. Everything is then
/// joined under `{basePath}/{sessionId}/uploads/`.
pub fn build_download_path(
    base_path: &Path,
    session_id: &str,
    relative_path: &str,
) -> Option<PathBuf> {
    let normalized = normalize_path(relative_path);
    if normalized.starts_with("..") {
        return None;
    }

    let base = base_path.to_string_lossy();
    let uploads_base = join_paths(&join_paths(base.as_ref(), session_id), "uploads");
    let redundant_prefixes = [format!("{uploads_base}{SEP}"), format!("{SEP}uploads{SEP}")];
    let clean_path = redundant_prefixes
        .iter()
        .find(|prefix| normalized.starts_with(prefix.as_str()))
        .map(|prefix| &normalized[prefix.len()..])
        .unwrap_or(normalized.as_str());

    Some(PathBuf::from(join_paths(&uploads_base, clean_path)))
}

/// `downloadAndSaveFile` (`filesApi.ts:219-267`) with the cwd supplied rather
/// than read, so the caller's workspace is explicit.
pub fn download_and_save_file_with_base(
    attachment: &FileSpec,
    config: &FilesApiConfig,
    base_path: &Path,
) -> DownloadResult {
    let FileSpec {
        file_id,
        relative_path,
    } = attachment;

    let Some(full_path) = build_download_path(base_path, &config.session_id, relative_path) else {
        return DownloadResult {
            file_id: file_id.clone(),
            path: String::new(),
            success: false,
            error: Some(format!("Invalid file path: {relative_path}")),
            bytes_written: None,
        };
    };

    let path_string = full_path.display().to_string();

    match download_file(file_id, config) {
        Ok(content) => {
            let directory_error = full_path
                .parent()
                .map(std::fs::create_dir_all)
                .and_then(|result| result.err());
            if let Some(error) = directory_error {
                return DownloadResult {
                    file_id: file_id.clone(),
                    path: path_string,
                    success: false,
                    error: Some(error.to_string()),
                    bytes_written: None,
                };
            }

            match std::fs::write(&full_path, &content) {
                Ok(()) => DownloadResult {
                    file_id: file_id.clone(),
                    path: path_string,
                    success: true,
                    error: None,
                    bytes_written: Some(content.len() as u64),
                },
                Err(error) => DownloadResult {
                    file_id: file_id.clone(),
                    path: path_string,
                    success: false,
                    error: Some(error.to_string()),
                    bytes_written: None,
                },
            }
        }
        Err(error) => DownloadResult {
            file_id: file_id.clone(),
            path: path_string,
            success: false,
            error: Some(error.message),
            bytes_written: None,
        },
    }
}

/// `downloadAndSaveFile`'s production entry: legacy uses `getCwd()`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn download_and_save_file(attachment: &FileSpec, config: &FilesApiConfig) -> DownloadResult {
    let base_path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    download_and_save_file_with_base(attachment, config, &base_path)
}

/// `parallelWithLimit` (`filesApi.ts:280-307`): fixed worker count, results in
/// input order. The legacy `Math.min(concurrency, items.length)` is preserved,
/// with a floor of one worker so a bad concurrency cannot silently skip files.
pub fn download_session_files_with_base(
    files: &[FileSpec],
    config: &FilesApiConfig,
    base_path: &Path,
    concurrency: usize,
) -> Vec<DownloadResult> {
    if files.is_empty() {
        return Vec::new();
    }

    let worker_count = concurrency.max(1).min(files.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<DownloadResult>>> = Mutex::new(vec![None; files.len()]);

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    if index >= files.len() {
                        break;
                    }
                    let result = download_and_save_file_with_base(&files[index], config, base_path);
                    results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())[index] = Some(result);
                }
            });
        }
    });

    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(|result| result.expect("every scheduled file has a result"))
        .collect()
}

/// `downloadSessionFiles` (`filesApi.ts:317-345`).
pub fn download_session_files(files: &[FileSpec], config: &FilesApiConfig) -> Vec<DownloadResult> {
    let base_path = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    download_session_files_with_base(files, config, &base_path, DEFAULT_CONCURRENCY)
}

/// `parseFileSpecs` (`filesApi.ts:722-748`).
///
/// Each argv element is additionally split on literal spaces (a sandbox gateway
/// may pass several specs in one string), empty fragments are dropped, and a
/// spec is `file_id:relative_path` on the first colon. Missing colon, empty id,
/// or empty path are skipped.
pub fn parse_file_specs(file_specs: &[String]) -> Vec<FileSpec> {
    parse_file_specs_logging(file_specs, &mut |_| {})
}

/// [`parse_file_specs`] with legacy's `logDebugError` line surfaced.
pub fn parse_file_specs_logging(
    file_specs: &[String],
    on_debug: &mut dyn FnMut(&str),
) -> Vec<FileSpec> {
    let mut files = Vec::new();

    let expanded_specs = file_specs
        .iter()
        .flat_map(|spec| spec.split(' '))
        .filter(|fragment| !fragment.is_empty());

    for spec in expanded_specs {
        let Some(colon_index) = spec.find(':') else {
            continue;
        };

        let file_id = &spec[..colon_index];
        let relative_path = &spec[colon_index + 1..];

        if file_id.is_empty() || relative_path.is_empty() {
            on_debug(&format!(
                "Invalid file spec: {spec}. Both file_id and path are required"
            ));
            continue;
        }

        files.push(FileSpec {
            file_id: file_id.to_owned(),
            relative_path: relative_path.to_owned(),
        });
    }

    files
}

/// Inputs `main.tsx:1311-1335` reads from parsed options and the environment.
pub struct FileDownloadInput<'a> {
    /// `options.file` (`main.tsx:1311-1313`).
    pub file: Option<&'a [String]>,
    /// `getSessionIngressAuthToken()` — `CLAUDE_CODE_SESSION_ACCESS_TOKEN`.
    pub session_access_token: Option<&'a str>,
    /// `process.env.CLAUDE_CODE_REMOTE_SESSION_ID`.
    pub remote_session_id: Option<&'a str>,
    /// `getSessionId()`.
    pub session_id: &'a str,
    /// `process.env.ANTHROPIC_BASE_URL`.
    pub anthropic_base_url: Option<&'a str>,
    /// `getOauthConfig().BASE_API_URL`.
    pub oauth_base_api_url: &'a str,
}

/// Result of the startup decision. Legacy side effects map to:
/// `Skipped`/`NoValidSpecs` → nothing to do, `ExitWithError` → write the
/// message to stderr and `process.exit(1)`, `Start` → keep the download
/// results for the pre-REPL await.
#[derive(Debug)]
pub enum FileDownloadPlan {
    /// No `--file` flag, or an empty list.
    Skipped,
    /// `main.tsx:1317-1320`.
    ExitWithError {
        message: &'static str,
        exit_code: i32,
    },
    /// Specs were supplied but none parsed; legacy starts no promise.
    NoValidSpecs,
    /// `main.tsx:1335`: `downloadSessionFiles(files, config)`.
    Start {
        files: Vec<FileSpec>,
        config: FilesApiConfig,
    },
}

/// The `--file` startup block (`main.tsx:1311-1335`).
///
/// Order is load-bearing: the ingress-token check runs before session-id
/// resolution and before parsing, so invalid specs with no token still exit.
pub fn plan_file_download(input: &FileDownloadInput<'_>) -> FileDownloadPlan {
    let Some(file_specs) = input.file else {
        return FileDownloadPlan::Skipped;
    };
    if file_specs.is_empty() {
        return FileDownloadPlan::Skipped;
    }

    let Some(session_token) = input.session_access_token.filter(|token| !token.is_empty()) else {
        return FileDownloadPlan::ExitWithError {
            message: SESSION_TOKEN_REQUIRED_MESSAGE,
            exit_code: EXIT_CODE_FAILURE,
        };
    };

    // `process.env.CLAUDE_CODE_REMOTE_SESSION_ID || getSessionId()`
    let file_session_id = input
        .remote_session_id
        .filter(|session| !session.is_empty())
        .unwrap_or(input.session_id);

    let files = parse_file_specs(file_specs);
    if files.is_empty() {
        return FileDownloadPlan::NoValidSpecs;
    }

    // `process.env.ANTHROPIC_BASE_URL || getOauthConfig().BASE_API_URL`
    let base_url = input
        .anthropic_base_url
        .filter(|url| !url.is_empty())
        .unwrap_or(input.oauth_base_api_url);

    FileDownloadPlan::Start {
        files,
        config: FilesApiConfig {
            oauth_token: session_token.to_owned(),
            base_url: Some(base_url.to_owned()),
            session_id: file_session_id.to_owned(),
        },
    }
}

/// The post-download warning at `main.tsx:3714-3720`.
pub fn download_failure_warning(results: &[DownloadResult]) -> Option<String> {
    let failed_count = results.iter().filter(|result| !result.success).count();
    (failed_count > 0).then(|| {
        format!(
            "Warning: {failed_count}/{} file(s) failed to download.",
            results.len()
        )
    })
}

#[cfg(test)]
#[path = "../tests/files_api_status_regressions.rs"]
mod status_regressions;


















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
