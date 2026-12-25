//! GitHub OAuth 2.0 Device Flow (RFC 8628) implementation.
//!
//! This module implements the device authorization grant flow for GitHub,
//! allowing users to authenticate without a browser redirect. The flow:
//! 1. Request a device code from GitHub
//! 2. Display the user code and verification URL to the user
//! 3. Poll for access token while user completes authorization
//! 4. Store the token securely

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// GitHub's OAuth device authorization endpoint
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
/// GitHub's OAuth access token endpoint
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
/// Default public client ID for Codeness.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEFAULT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";

/// GitHub's JSON responses are small. Bound them before parsing so a broken or
/// hostile endpoint cannot force an unbounded allocation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_GITHUB_RESPONSE_BYTES: usize = 64 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_GITHUB_TOKEN_BYTES: u64 = 64 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_DEVICE_CODE_BYTES: usize = 4 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_USER_CODE_BYTES: usize = 64;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_ACCESS_TOKEN_BYTES: usize = 16 * 1024;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_POLL_INTERVAL_SECS: u64 = 60;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_DEVICE_EXPIRES_IN_SECS: u64 = 24 * 60 * 60;

/// Response from GitHub's device code endpoint
#[derive(Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

impl std::fmt::Debug for DeviceCodeResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeviceCodeResponse")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

/// Response from GitHub's access token endpoint
#[derive(Debug, Deserialize)]
#[serde(untagged)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TokenResponse {
    Success(AccessToken),
    Error(TokenError),
}

#[derive(Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AccessToken {
    pub access_token: String,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub scope: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn default_token_type() -> String {
    "bearer".to_owned()
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AccessToken")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TokenError {
    pub error: String,
    pub error_description: Option<String>,
}

/// Stored token with metadata
#[derive(Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StoredToken {
    pub access_token: String,
    pub token_type: String,
    pub scope: String,
    #[serde(with = "time::serde::timestamp")]
    pub created_at: time::OffsetDateTime,
}

impl std::fmt::Debug for StoredToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredToken")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
async fn read_limited_async_response(
    mut response: reqwest::Response,
    limit: usize,
    what: &str,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("{what} response exceeded the {limit}-byte limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("could not read the {what} response"))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            bail!("{what} response exceeded the {limit}-byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn validate_component(value: &str, field: &str, max_bytes: usize) -> Result<()> {
    if value.trim().is_empty() {
        bail!("GitHub {field} is empty");
    }
    if value.len() > max_bytes {
        bail!("GitHub {field} exceeded the {max_bytes}-byte limit");
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        bail!("GitHub {field} contains whitespace or control characters");
    }
    Ok(())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn validate_device_response(response: DeviceCodeResponse) -> Result<DeviceCodeResponse> {
    validate_component(&response.device_code, "device_code", MAX_DEVICE_CODE_BYTES)?;
    validate_component(&response.user_code, "user_code", MAX_USER_CODE_BYTES)?;
    if response.expires_in == 0 || response.expires_in > MAX_DEVICE_EXPIRES_IN_SECS {
        bail!(
            "GitHub device authorization expiry is outside the supported range \
             (1..={MAX_DEVICE_EXPIRES_IN_SECS} seconds)"
        );
    }
    let verification = reqwest::Url::parse(&response.verification_uri)
        .context("GitHub returned an invalid device verification URL")?;
    if verification.scheme() != "https"
        || verification.host_str() != Some("github.com")
        || !verification.username().is_empty()
        || verification.password().is_some()
    {
        bail!("GitHub returned an unexpected device verification URL; refusing to display it");
    }
    Ok(response)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn diagnostic_text(value: &str) -> String {
    let redacted = crate::error_log::redact_credentials(value);
    redacted
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(512)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn validate_access_token(token: &str, field: &str) -> Result<()> {
    validate_component(token, field, MAX_ACCESS_TOKEN_BYTES)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_github_oauth_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        // Never follow redirects when posting device-flow OAuth client/device credentials.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build GitHub OAuth client")
}

/// Device flow orchestrator
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DeviceFlow {
    client_id: String,
    device_code: String,
    user_code: String,
    verification_uri: String,
    interval: Duration,
    expires_at: std::time::Instant,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DeviceFlow {
    /// Initiate the device authorization flow with GitHub.
    /// Returns a DeviceFlow instance ready to poll for the token.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub async fn initiate() -> Result<Self> {
        Self::initiate_with_client_id(DEFAULT_CLIENT_ID).await
    }

    /// Initiate with a custom client ID (for testing or custom apps)
    pub async fn initiate_with_client_id(client_id: &str) -> Result<Self> {
        validate_component(client_id, "client_id", 256)?;
        let client = build_github_oauth_client()?;

        let response = client
            .post(DEVICE_CODE_URL)
            .header("Accept", "application/json")
            .form(&[("client_id", client_id), ("scope", "repo,workflow")])
            .send()
            .await
            .context("Failed to request device code from GitHub")?;

        let status = response.status();
        let body =
            read_limited_async_response(response, MAX_GITHUB_RESPONSE_BYTES, "GitHub device code")
                .await?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&body);
            bail!(
                "GitHub device code request failed with status {status}: {}",
                diagnostic_text(&detail)
            );
        }

        let device_response: DeviceCodeResponse =
            serde_json::from_slice(&body).context("Failed to parse device code response")?;
        let device_response = validate_device_response(device_response)?;

        Ok(Self {
            client_id: client_id.to_owned(),
            device_code: device_response.device_code,
            user_code: device_response.user_code,
            verification_uri: device_response.verification_uri,
            interval: Duration::from_secs(
                device_response.interval.clamp(1, MAX_POLL_INTERVAL_SECS),
            ),
            expires_at: std::time::Instant::now() + Duration::from_secs(device_response.expires_in),
        })
    }

    /// Display instructions to the user for completing authorization
    pub fn display_instructions(&self) {
        println!("\n╭─────────────────────────────────────────╮");
        println!("│  GitHub Device Authorization Required  │");
        println!("╰─────────────────────────────────────────╯\n");
        println!("To authorize CodeNess, please:");
        println!("  1. Visit: {}", self.verification_uri);
        println!("  2. Enter code: {}\n", self.user_code);
        println!("Waiting for authorization...");
    }

    /// Poll for the access token until authorization completes or expires.
    /// This is a blocking call that handles the polling loop internally.
    pub async fn poll_token(&self) -> Result<AccessToken> {
        let client = build_github_oauth_client()?;
        let mut interval = self.interval;

        loop {
            let now = std::time::Instant::now();
            if now >= self.expires_at {
                bail!("Device authorization expired. Please try again.");
            }

            tokio::time::sleep(interval.min(self.expires_at - now)).await;
            if std::time::Instant::now() >= self.expires_at {
                bail!("Device authorization expired. Please try again.");
            }

            let response = client
                .post(ACCESS_TOKEN_URL)
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("device_code", self.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send()
                .await
                .context("Failed to poll for access token")?;

            let status = response.status();
            let body = read_limited_async_response(
                response,
                MAX_GITHUB_RESPONSE_BYTES,
                "GitHub token polling",
            )
            .await?;
            if !status.is_success() {
                let detail = String::from_utf8_lossy(&body);
                bail!(
                    "GitHub token polling failed with status {status}: {}",
                    diagnostic_text(&detail)
                );
            }

            let token_response: TokenResponse =
                serde_json::from_slice(&body).context("Failed to parse token response")?;

            match token_response {
                TokenResponse::Success(token) => {
                    validate_access_token(&token.access_token, "access_token")?;
                    println!("✓ Authorization successful!");
                    return Ok(token);
                }
                TokenResponse::Error(error) => match error.error.as_str() {
                    "authorization_pending" => {
                        // User hasn't authorized yet, keep polling
                        continue;
                    }
                    "slow_down" => {
                        // RFC 8628: increase the polling interval by five seconds
                        // for this and every subsequent request.
                        interval = interval
                            .saturating_add(Duration::from_secs(5))
                            .min(Duration::from_secs(MAX_POLL_INTERVAL_SECS));
                        continue;
                    }
                    "expired_token" => {
                        anyhow::bail!("Device code expired. Please try again.");
                    }
                    "access_denied" => {
                        anyhow::bail!("Authorization was denied by the user.");
                    }
                    _ => {
                        bail!(
                            "GitHub authorization error: {} - {}",
                            error.error,
                            diagnostic_text(&error.error_description.unwrap_or_default())
                        );
                    }
                },
            }
        }
    }

    /// Run the complete device flow: initiate, display instructions, and poll for token
    pub async fn authorize() -> Result<AccessToken> {
        let flow = Self::initiate().await?;
        flow.display_instructions();
        flow.poll_token().await
    }
}

/// Get the path to the token storage file: ~/.codeness/github_token.json
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn token_path() -> Result<PathBuf> {
    Ok(crate::auth::config_dir()?.join("github_token.json"))
}

/// Store an access token to ~/.codeness/github_token.json
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn store_token(token: &AccessToken) -> Result<()> {
    let path = token_path()?;
    store_token_at(&path, token)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn store_token_at(path: &Path, token: &AccessToken) -> Result<()> {
    validate_access_token(&token.access_token, "access_token")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create the codeness config directory {}",
                parent.display()
            )
        })?;
    }

    let stored = StoredToken {
        access_token: token.access_token.clone(),
        token_type: token.token_type.clone(),
        scope: token.scope.clone(),
        created_at: time::OffsetDateTime::now_utc(),
    };

    let json = serde_json::to_string_pretty(&stored).context("Failed to serialize token")?;

    if let Some(warning) = crate::auth::write_private_credential_file(path, json.as_bytes())? {
        eprintln!("{warning}");
    }
    Ok(())
}

/// Load the stored token from ~/.codeness/github_token.json
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_token() -> Result<StoredToken> {
    let path = token_path()?;
    load_token_at(&path)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn load_token_at(path: &Path) -> Result<StoredToken> {
    let json = crate::auth::read_private_credential_file_zeroizing(
        path,
        MAX_GITHUB_TOKEN_BYTES,
        "GitHub token file",
        "authenticate again with /install-github-app --oauth",
    )?;
    let token: StoredToken = serde_json::from_slice(&json).with_context(|| {
        format!(
            "Failed to parse token file {}; authenticate again with \
             /install-github-app --oauth",
            path.display()
        )
    })?;
    validate_access_token(&token.access_token, "stored access_token")?;
    Ok(token)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn has_token_at(path: &Path) -> bool {
    load_token_at(path).is_ok()
}

/// Check if a valid token exists
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_token() -> bool {
    token_path().is_ok_and(|path| has_token_at(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn drain_request_head(stream: &mut std::net::TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 8 * 1024 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
    }

    #[tokio::test]
    async fn github_oauth_client_refuses_redirects_and_bounds_response_size() {
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect target");
        let target_port = target_listener.local_addr().unwrap().port();
        target_listener
            .set_nonblocking(true)
            .expect("nonblocking target");
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_done = Arc::new(AtomicBool::new(false));
        let target_hit_bg = Arc::clone(&target_hit);
        let target_done_bg = Arc::clone(&target_done);
        let target_thread = std::thread::spawn(move || {
            while !target_done_bg.load(Ordering::SeqCst) {
                match target_listener.accept() {
                    Ok((mut stream, _)) => {
                        target_hit_bg.store(true, Ordering::SeqCst);
                        drain_request_head(&mut stream);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").expect("bind github origin");
        let origin_port = origin_listener.local_addr().unwrap().port();
        let origin_thread = std::thread::spawn(move || {
            // Request 1: 302 redirect to target
            let (mut s1, _) = origin_listener.accept().expect("accept redirect request");
            drain_request_head(&mut s1);
            let redirect_resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s1.write_all(redirect_resp.as_bytes());

            // Request 2: oversized body without Content-Length
            let (mut s2, _) = origin_listener.accept().expect("accept oversize request");
            drain_request_head(&mut s2);
            let _ = s2.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            );
            let oversize = vec![b'a'; MAX_GITHUB_RESPONSE_BYTES + 128];
            let _ = s2.write_all(&oversize);
        });

        let client = build_github_oauth_client().expect("build github client");

        let redirect_response = client
            .post(format!("http://127.0.0.1:{origin_port}/login/device/code"))
            .header("Authorization", "Bearer synthetic-github-bearer-token")
            .send()
            .await
            .expect("receive 302 directly");
        assert_eq!(redirect_response.status(), reqwest::StatusCode::FOUND);

        let oversize_response = client
            .post(format!(
                "http://127.0.0.1:{origin_port}/login/oauth/access_token"
            ))
            .send()
            .await
            .expect("receive 200 stream");
        let err = read_limited_async_response(
            oversize_response,
            MAX_GITHUB_RESPONSE_BYTES,
            "GitHub test",
        )
        .await
        .expect_err("oversized GitHub response must be rejected");
        assert!(
            err.to_string().contains("byte limit"),
            "unexpected oversize error: {err:#}"
        );

        origin_thread.join().expect("origin server join");
        target_done.store(true, Ordering::SeqCst);
        target_thread.join().expect("target server join");
        assert!(
            !target_hit.load(Ordering::SeqCst),
            "GitHub OAuth client must never follow 302 redirects"
        );
    }

    #[test]
    fn github_token_storage_round_trips_and_redacts_debug() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("github_token.json");
        let synthetic_secret = "gho_synthetic_test_token_1234567890";
        let token = AccessToken {
            access_token: synthetic_secret.to_owned(),
            token_type: "bearer".to_owned(),
            scope: "repo".to_owned(),
        };
        store_token_at(&path, &token).expect("store synthetic github token");
        let loaded = load_token_at(&path).expect("load synthetic github token");
        assert_eq!(loaded.access_token, synthetic_secret);
        let debug = format!("{loaded:?}");
        assert!(!debug.contains(synthetic_secret));
        assert!(debug.contains("<redacted>"));
    }
}
