//! `src/commands/remote-setup/` — the `web-setup` command
//! (`index.ts` 20 L + `remote-setup.tsx` 186 L + `api.ts` 182 L).
//!
//! ## Row provenance
//!
//! FEATURE_INVENTORY.md §2's IDE/desktop/chrome/mobile row named this the one
//! command of its group that was *genuinely absent*: legacy registers it under
//! the name **`web-setup`** (`remote-setup/index.ts:7`, not `remote-setup`),
//! and `git grep -n web-setup -- rust/` returned 0. This module is that
//! command's port.
//!
//! ## What is implemented, what stays a named seam
//!
//! Reproduced end to end, with legacy's own strings:
//!
//! - the login/GitHub-CLI check cascade (`remote-setup.tsx:23-61`), including
//!   the two-spawn shape — `getGhAuthStatus` runs `gh auth token` with
//!   `stdout: 'ignore'` so the token never enters the process
//!   (`ghAuthStatus.ts:26-28`), and the confirm flow runs it a SECOND time
//!   with stdout piped to actually read it (`remote-setup.tsx:43-50`);
//! - the import-token wire contract (`api.ts:51-100`): URL, header stack
//!   (`getOAuthHeaders` + `anthropic-beta: ccr-byoc-2025-07-29` +
//!   `x-organization-uuid` — the same stack [`crate::teleport::
//!   sessions_headers`] already builds), the `{ token }` body, and the
//!   200/400/401/other/transport status map (`validateStatus: () => true`,
//!   `api.ts:75`, so only a transport error becomes `network`);
//! - the best-effort default environment creation (`api.ts:119-168`), whose
//!   request body is the fixed `DEFAULT_CLOUD_ENVIRONMENT_REQUEST` shape and
//!   whose failure is non-fatal by construction;
//! - the redaction wrapper (`api.ts:16-33`): the raw token exists at exactly
//!   one place, the HTTP body.
//!
//! The remaining seam is the **interactive confirm** (`remote-setup.tsx:159-182`):
//! legacy shows a Continue/Cancel `<Select>` and uploads the token only after
//! Continue. The Rust front end renders no dialog and a slash handler returns
//! one message, so `web_setup_text` stops at the dialog with its text verbatim
//! and performs NO upload — the same Class-C shape as `chrome_text` (no menu,
//! no browser) and `voice_text` (no capture). The Continue branch itself is
//! implemented behind a transport seam rather than left as a TODO:
//! [`upload_github_token`] is its orchestration core and [`continue_web_setup`]
//! is the leaf that runs it and returns legacy's `onDone` text, so mounting it
//! in `web_setup_text`'s `HasGhToken` arm is a call, not an implementation.
//! Both credential facts that seam needs are sourced: the bearer and the org
//! UUID legacy's `prepareApiRequest` requires (`api.ts:59`,
//! [`crate::teleport::prepare_api_request`]) come from
//! `SlashCredentials::{oauth_token, organization_uuid}` — `commands.rs:16027-16030`
//! records that the org UUID is now sourced through
//! `remote_trigger::resolve_organization_uuid` over the persisted account
//! record (the profile-fetch fallback in `client.ts:446-455` is out of that
//! seam).
//!
//! ## Gate
//!
//! `isEnabled` is `getFeatureValue_CACHED_MAY_BE_STALE('tengu_cobalt_lantern',
//! false) && isPolicyAllowed('allow_remote_sessions')` (`index.ts:13-16`) and
//! `isHidden` is `!isPolicyAllowed('allow_remote_sessions')` (`index.ts:17-19`).
//! The Rust CLI has no GrowthBook reader and no `policyLimits` subsystem, so
//! both legs fold into the documented local stand-in `CODENESS_WEB_SETUP_ALLOWED`
//! (`commands.rs` [`SlashGates`]), default closed — the operator-facing
//! contract the `/advisor` and `/voice` stand-ins already established.

use serde_json::{Value, json};

use crate::teleport::{environment_headers, sessions_headers};

/// A real GitHub token is short. Refuse oversized `gh` output before it is
/// wrapped or persisted; this also bounds the header/body we later build.
const MAX_GITHUB_TOKEN_BYTES: usize = 16 * 1024;
/// `gh auth token` should only ever emit one short line.
const MAX_GH_STDOUT_BYTES: usize = 64 * 1024;
/// Server replies for these two setup calls are tiny status envelopes.
const MAX_WEB_SETUP_RESPONSE_BYTES: usize = 1024 * 1024;

/// `api.ts:7`.
pub const CCR_BYOC_BETA_HEADER: &str = "ccr-byoc-2025-07-29";

/// `CLAUDE_AI_ORIGIN` (`src/constants/oauth.ts:90`). BASE_API_URL
/// (`:85`) is a parameter on the request builders, matching
/// [`crate::teleport`]'s convention.
pub const CLAUDE_AI_ORIGIN: &str = "https://claude.ai";

/// `getCodeWebUrl` (`api.ts:180-182`).
pub fn code_web_url(claude_ai_origin: &str) -> String {
    format!("{claude_ai_origin}/code")
}

// ---------------------------------------------------------------------------
// the redaction wrapper (api.ts:16-33)
// ---------------------------------------------------------------------------

/// Wraps a raw GitHub token so its string representation is redacted.
///
/// `String(token)`, template literals and `JSON.stringify` all show
/// `[REDACTED:gh-token]`; [`Self::reveal`] is called only where the raw value
/// is placed into an HTTP body (`api.ts:74`). The wrapper deliberately does
/// not derive `Serialize`: a type that serializes to its raw value would
/// defeat the wrapper the first time something logged it as JSON.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedGithubToken {
    value: String,
}

impl RedactedGithubToken {
    /// `new RedactedGithubToken(trimmed)` (`remote-setup.tsx:59`).
    pub fn new(raw: &str) -> Self {
        Self {
            value: raw.to_owned(),
        }
    }

    /// The single sanctioned read (`api.ts:21-23`).
    pub fn reveal(&self) -> &str {
        &self.value
    }

    /// Provider tokens are opaque but never contain CR/LF or other controls,
    /// and are far below this bound. Reject before any request is built.
    pub fn is_usable(&self) -> bool {
        !self.value.is_empty()
            && self.value.len() <= MAX_GITHUB_TOKEN_BYTES
            && !self.value.chars().any(char::is_control)
    }
}

impl std::fmt::Display for RedactedGithubToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `toString()` (`api.ts:24-26`).
        f.write_str("[REDACTED:gh-token]")
    }
}

impl std::fmt::Debug for RedactedGithubToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `Symbol.for('nodejs.util.inspect.custom')` (`api.ts:30-32`) — debug
        // output is the path a Rust log would take, so it redacts too.
        f.write_str("[REDACTED:gh-token]")
    }
}

// ---------------------------------------------------------------------------
// the login / gh check cascade (remote-setup.tsx:13-61)
// ---------------------------------------------------------------------------

/// `GhAuthStatus` (`ghAuthStatus.ts:4-8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhAuthStatus {
    Authenticated,
    NotAuthenticated,
    NotInstalled,
}

/// `CheckResult` (`remote-setup.tsx:13-22`).
#[derive(Clone, Debug, PartialEq)]
pub enum CheckResult {
    NotSignedIn,
    HasGhToken(RedactedGithubToken),
    GhNotInstalled,
    GhNotAuthenticated,
}

/// `checkLoginState` (`remote-setup.tsx:23-61`), as a pure decision over the
/// three facts its async body gathers in order.
///
/// The facts come from the callers' real spawns: `signed_in` is
/// `isSignedIn()` (`api.ts:171-178`, `prepareApiRequest` success — the Rust
/// caller passes `SlashState::first_party_oauth`, which covers the OAuth
/// token leg; the org-UUID half is `SlashCredentials::organization_uuid`,
/// resolved via `remote_trigger::resolve_organization_uuid` — see the
/// command doc), and `status`/`token` are the two `gh auth
/// token` spawns of `getGhAuthStatus` (`ghAuthStatus.ts:16-29`, output
/// ignored) and `remote-setup.tsx:43-50` (stdout piped).
///
/// Order is load-bearing and pinned by tests: the signed-in check precedes
/// any gh spawn, `not_installed` outranks `not_authenticated`, and an EMPTY
/// piped token is `not_authenticated` (`:52-56`).
pub fn check_login_state(
    signed_in: bool,
    status: GhAuthStatus,
    token: Option<String>,
) -> CheckResult {
    if !signed_in {
        return CheckResult::NotSignedIn;
    }
    match status {
        GhAuthStatus::NotInstalled => return CheckResult::GhNotInstalled,
        GhAuthStatus::NotAuthenticated => return CheckResult::GhNotAuthenticated,
        GhAuthStatus::Authenticated => {}
    }
    match token {
        Some(raw) => {
            let token = RedactedGithubToken::new(raw.trim());
            if token.is_usable() {
                CheckResult::HasGhToken(token)
            } else {
                CheckResult::GhNotAuthenticated
            }
        }
        // `if (!trimmed) return { status: 'gh_not_authenticated' }` (:52-56).
        _ => CheckResult::GhNotAuthenticated,
    }
}

/// One completed `gh` spawn (`execa` with `timeout: 5000`, `reject: false`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GhRun {
    Completed {
        /// `exitCode === 0`.
        exit_success: bool,
        /// Piped stdout when the caller captures it; empty when legacy passes
        /// `stdout: 'ignore'`.
        stdout: String,
    },
    /// execa's `timeout: 5000` kills the child; with `reject: false` that
    /// surfaces as a failed result, so both callers read "not authenticated".
    TimedOut,
    /// The spawn itself failed — for the status probe this is the
    /// `which('gh')` miss leg (`ghAuthStatus.ts:18-20`).
    CouldNotStart,
}

/// `gh auth token` with the legacy 5-second budget, polled so the child is
/// killed rather than waited on forever (`std` has no execa timeout).
fn run_gh(args: &[&str], capture_stdout: bool) -> GhRun {
    use std::process::{Command, Stdio};
    let mut command = Command::new("gh");
    command.args(args);
    command.stdout(if capture_stdout {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command.stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return GhRun::CouldNotStart;
    };
    // `timeout: 5000` (`ghAuthStatus.ts:24`, `remote-setup.tsx:48`).
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(5000);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    let Some(status) = status else {
        return GhRun::TimedOut;
    };
    let stdout = if capture_stdout {
        child
            .stdout
            .take()
            .map(|pipe| {
                use std::io::Read;
                let mut text = String::new();
                let _ = pipe
                    .take(MAX_GH_STDOUT_BYTES as u64)
                    .read_to_string(&mut text);
                text
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    GhRun::Completed {
        exit_success: status.success(),
        stdout,
    }
}

/// `checkLoginState` as legacy RUNS it (`remote-setup.tsx:90-117`): the
/// signed-in probe first, the status spawn only if signed in, the piped
/// token spawn only if authenticated. [`check_login_state`] is the decision
/// core over already-gathered facts; THIS one owns the spawn order, so
/// tests can pin that a signed-out or unauthenticated session runs no
/// second spawn.
pub fn check_login_state_ordered(
    signed_in: bool,
    status_probe: impl FnOnce() -> GhAuthStatus,
    token_probe: impl FnOnce() -> Option<String>,
) -> CheckResult {
    if !signed_in {
        return CheckResult::NotSignedIn;
    }
    let status = status_probe();
    if !matches!(status, GhAuthStatus::Authenticated) {
        return check_login_state(true, status, None);
    }
    check_login_state(true, status, token_probe())
}

/// `getGhAuthStatus` (`ghAuthStatus.ts:16-29`): the real probe. Runs
/// `gh auth token` — NOT `auth status`, which would hit GitHub's network API
/// (`:11-13` — the comment is legacy's own) — with stdout discarded, so the
/// token never enters this process. A spawn failure maps to `not_installed`
/// (the `which` leg); a timeout maps to `not_authenticated` (execa timeout +
/// `reject: false` reads as a failed run).
pub fn gh_auth_status() -> GhAuthStatus {
    match run_gh(&["auth", "token"], false) {
        GhRun::CouldNotStart => GhAuthStatus::NotInstalled,
        GhRun::TimedOut => GhAuthStatus::NotAuthenticated,
        GhRun::Completed { exit_success, .. } => {
            if exit_success {
                GhAuthStatus::Authenticated
            } else {
                GhAuthStatus::NotAuthenticated
            }
        }
    }
}

/// The second, piped spawn (`remote-setup.tsx:43-50`): `gh auth token` with
/// stdout read, `stderr: 'ignore'`, trimmed; an empty read is no token.
pub fn gh_auth_token_value() -> Option<String> {
    match run_gh(&["auth", "token"], true) {
        GhRun::Completed { stdout, .. } => {
            let trimmed = stdout.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        // A second-spawn failure in legacy would reject `checkLoginState`'s
        // promise with nothing catching it; the honest Rust arm is the same
        // outcome an empty read produces.
        GhRun::TimedOut | GhRun::CouldNotStart => None,
    }
}

// ---------------------------------------------------------------------------
// import-token (api.ts:45-100)
// ---------------------------------------------------------------------------

/// A fully-built request: everything the caller needs to send it, so tests
/// can pin the wire contract byte-exactly without a network.
#[derive(Clone, Debug, PartialEq)]
pub struct WireRequest {
    pub url: String,
    /// Insertion order preserved; legacy builds a plain object literal
    /// (`api.ts:65-69`).
    pub headers: Vec<(&'static str, String)>,
    pub body: Value,
}

/// `importGithubToken`'s request (`api.ts:64-75`): POST
/// `{BASE_API_URL}/v1/code/github/import-token`, OAuth headers plus the
/// `ccr-byoc` beta header plus the org UUID, and the token revealed exactly
/// once — into the body.
pub fn import_token_request(
    base_api_url: &str,
    access_token: &str,
    org_uuid: &str,
    token: &RedactedGithubToken,
) -> WireRequest {
    let headers = sessions_headers(access_token, org_uuid);
    debug_assert!(
        headers
            .iter()
            .any(|(name, value)| *name == "anthropic-beta" && value == CCR_BYOC_BETA_HEADER),
        "sessions_headers must carry the ccr-byoc beta header api.ts:67 names"
    );
    WireRequest {
        url: format!("{base_api_url}/v1/code/github/import-token"),
        headers,
        body: json!({ "token": token.reveal() }),
    }
}

/// What sending the import request produced (`validateStatus: () => true` at
/// `api.ts:75` means every status resolves; only a transport error throws).
#[derive(Clone, Debug, PartialEq)]
pub enum ImportTokenSend {
    Status { status: u16, body: Value },
    Transport { message: String },
}

/// `ImportTokenError` (`api.ts:39-43`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportTokenError {
    NotSignedIn,
    InvalidToken,
    Server { status: u16 },
    Network,
}

/// `ImportTokenResult` (`api.ts:35-37`). The username is an Option because a
/// corrupt 200 body would interpolate as the literal `undefined` in legacy's
/// template literal (`remote-setup.tsx:150`) — pinned by the message test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportTokenResult {
    pub github_username: Option<String>,
}

/// The status map of `importGithubToken` (`api.ts:77-99`).
pub fn import_token_result(send: ImportTokenSend) -> Result<ImportTokenResult, ImportTokenError> {
    match send {
        ImportTokenSend::Transport { .. } => Err(ImportTokenError::Network),
        ImportTokenSend::Status { status, body } => match status {
            200 => Ok(ImportTokenResult {
                github_username: body
                    .get("github_username")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }),
            400 => Err(ImportTokenError::InvalidToken),
            401 => Err(ImportTokenError::NotSignedIn),
            other => Err(ImportTokenError::Server { status: other }),
        },
    }
}

/// `errorMessage` (`remote-setup.tsx:62-73`), verbatim.
pub fn import_error_message(err: &ImportTokenError, code_url: &str) -> String {
    let code_url = terminal_safe(code_url, 2_048);
    match err {
        ImportTokenError::NotSignedIn => {
            format!("Login failed. Please visit {code_url} and login using the GitHub App")
        }
        ImportTokenError::InvalidToken => {
            "GitHub rejected that token. Run `gh auth login` and try again.".to_owned()
        }
        ImportTokenError::Server { status } => {
            format!("Server error ({status}). Try again in a moment.")
        }
        ImportTokenError::Network => "Couldn't reach the server. Check your connection.".to_owned(),
    }
}

/// The success half of `handleConfirm`'s `onDone` (`remote-setup.tsx:150`):
/// `Connected as ${result.github_username}. Opened ${url}` — with JS's
/// interpolation of an absent username, which is the literal `undefined`.
pub fn success_message(github_username: Option<&str>, code_url: &str) -> String {
    let username = github_username
        .map(|name| terminal_safe(name, 80))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "undefined".to_owned());
    let code_url = terminal_safe(code_url, 2_048);
    format!("Connected as {username}. Opened {code_url}")
}

/// Values in this module's messages can come from the API (the GitHub
/// username) or a caller-supplied URL. Strip terminal control characters and
/// cap the display length so a response cannot rewrite the terminal state.
fn terminal_safe(value: &str, limit: usize) -> String {
    value
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{2028}'
                        | '\u{2029}'
                )
        })
        .take(limit)
        .collect()
}

// ---------------------------------------------------------------------------
// default environment (api.ts:102-168)
// ---------------------------------------------------------------------------

/// `createDefaultEnvironment`'s request (`api.ts:134-162`): the public path
/// (`/v1/environment_providers/cloud/create` — `:131-133` explains why not
/// the `/private/organizations/` one), OAuth headers plus the org UUID and
/// **no** beta header, and the fixed onboarding body.
pub fn create_default_environment_request(
    base_api_url: &str,
    access_token: &str,
    org_uuid: &str,
) -> WireRequest {
    WireRequest {
        url: format!("{base_api_url}/v1/environment_providers/cloud/create"),
        headers: environment_headers(access_token, org_uuid),
        body: json!({
            "name": "Default",
            "kind": "anthropic_cloud",
            "description": "Default - trusted network access",
            "config": {
                "environment_type": "anthropic",
                "cwd": "/home/user",
                "init_script": null,
                "environment": {},
                "languages": [
                    { "name": "python", "version": "3.11" },
                    { "name": "node", "version": "20" },
                ],
                "network_config": {
                    "allowed_hosts": [],
                    "allow_default_hosts": true,
                },
            },
        }),
    }
}

/// What sending the create request produced (`validateStatus: () => true`,
/// `api.ts:162`).
#[derive(Clone, Debug, PartialEq)]
pub enum CreateEnvironmentSend {
    Status(u16),
    Transport { message: String },
}

/// The tail of `createDefaultEnvironment` (`api.ts:164-167`): 2xx is success;
/// every other outcome — status or transport — is a swallowed `false`,
/// because the token import already succeeded.
pub fn create_default_environment_result(send: CreateEnvironmentSend) -> bool {
    match send {
        CreateEnvironmentSend::Status(status) => (200..300).contains(&status),
        CreateEnvironmentSend::Transport { .. } => false,
    }
}

/// `hasExistingEnvironment` (`api.ts:102-109`): a failed environments fetch
/// reads as "none" so the create still runs.
pub fn has_existing_environment(
    environments: &Result<Vec<crate::teleport::EnvironmentResource>, String>,
) -> bool {
    environments
        .as_deref()
        .map_or(false, |list| !list.is_empty())
}

// ---------------------------------------------------------------------------
// the Continue branch (remote-setup.tsx:127-151)
// ---------------------------------------------------------------------------

/// What the Continue branch reports to `onDone`.
#[derive(Clone, Debug, PartialEq)]
pub enum UploadOutcome {
    /// `!result.ok` → `onDone(errorMessage(...))` (`:132-139`).
    ImportFailed(ImportTokenError),
    /// Success: the import result plus whether the best-effort environment
    /// creation reported success (`:141-151` — the message does not use it;
    /// legacy logs and opens the browser either way).
    Connected {
        github_username: Option<String>,
        environment_created: bool,
    },
}

/// The Continue branch of the dialog (`remote-setup.tsx:127-151`), as a pure
/// orchestration over two send seams.
///
/// Legacy order, pinned by tests: `prepareApiRequest` (the `not_signed_in`
/// arm of the import), the import POST, and only on success the best-effort
/// environment creation — a failed import never calls
/// `createDefaultEnvironment`, and a failed create never fails the flow.
/// The raw token exists only inside [`import_token_request`]'s body.
pub fn upload_github_token(
    token: &RedactedGithubToken,
    creds: Result<(String, String), String>,
    environments: Result<Vec<crate::teleport::EnvironmentResource>, String>,
    base_api_url: &str,
    import_send: impl FnOnce(WireRequest) -> ImportTokenSend,
    create_send: impl FnOnce(WireRequest) -> CreateEnvironmentSend,
) -> UploadOutcome {
    if !token.is_usable() {
        return UploadOutcome::ImportFailed(ImportTokenError::InvalidToken);
    }
    let (access_token, org_uuid) = match creds {
        // `prepareApiRequest()` throwing → `{ kind: 'not_signed_in' }`
        // (`api.ts:57-62`).
        Ok(creds) => creds,
        Err(_) => return UploadOutcome::ImportFailed(ImportTokenError::NotSignedIn),
    };
    let import = import_send(import_token_request(
        base_api_url,
        &access_token,
        &org_uuid,
        token,
    ));
    let imported = match import_token_result(import) {
        Ok(imported) => imported,
        Err(err) => return UploadOutcome::ImportFailed(err),
    };
    // Token import succeeded; environment creation is best-effort
    // (`api.ts:111-118` — legacy's own comment) and still runs when the
    // environments fetch fails (`hasExistingEnvironment` reads that as
    // "none").
    let environment_created = {
        let existing = has_existing_environment(&environments);
        if existing {
            true
        } else {
            create_default_environment_result(create_send(create_default_environment_request(
                base_api_url,
                &access_token,
                &org_uuid,
            )))
        }
    };
    UploadOutcome::Connected {
        github_username: imported.github_username,
        environment_created,
    }
}

// ---------------------------------------------------------------------------
// the Continue mount (remote-setup.tsx:127-151 behind a transport seam)
// ---------------------------------------------------------------------------

/// `timeout: 15000` on both POSTs (`api.ts:75`, `api.ts:162`).
pub const WEB_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(15_000);

/// axios' default `Accept`, which the production transport sends with both
/// POSTs (the value `remote_trigger::HttpTransport` already sends).
const AXIOS_DEFAULT_ACCEPT: &str = "application/json, text/plain, */*";

/// The two POSTs of the Continue branch, as one seam.
///
/// `validateStatus: () => true` (`api.ts:75`, `:162`) makes every received
/// status a value, so an implementation must never turn a 4xx/5xx into its own
/// error arm: the `Status` variants carry the status, and only a transport
/// failure becomes `Transport`.
pub trait WebSetupTransport {
    fn import_token(&self, request: WireRequest) -> ImportTokenSend;
    fn create_environment(&self, request: WireRequest) -> CreateEnvironmentSend;
}

/// The production transport: `reqwest::blocking` on legacy's 15s budget,
/// sending the exact [`WireRequest`] the URL builders produced.
pub struct WebSetupHttp {
    client: reqwest::blocking::Client,
}

impl WebSetupHttp {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(WEB_SETUP_TIMEOUT)
            // These POSTs carry a GitHub token in the body. A redirect is not
            // part of the wire contract and following one could replay that
            // body to an unexpected origin.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(Self { client })
    }

    /// Async proof-of-concept: POST using tokio runtime bridge.
    ///
    /// This demonstrates the Phase 1 async migration pattern: blocking code
    /// can call this method, which internally uses the tokio runtime bridge
    /// to execute async reqwest operations.
    #[allow(dead_code)]
    fn post_async(&self, request: &WireRequest) -> Result<(u16, Value), String> {
        // Bridge from blocking context to async via runtime::block_on
        crate::runtime::block_on(async {
            let client = reqwest::Client::builder()
                .timeout(WEB_SETUP_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|error| error.to_string())?;

            let mut call = client
                .post(&request.url)
                .header(reqwest::header::ACCEPT, AXIOS_DEFAULT_ACCEPT);
            for (name, value) in &request.headers {
                call = call.header(*name, value);
            }
            let body = serde_json::to_string(&request.body).map_err(|error| error.to_string())?;
            let response = call
                .body(body)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status().as_u16();
            let bytes = response.bytes().await.map_err(|error| error.to_string())?;

            if bytes.len() > MAX_WEB_SETUP_RESPONSE_BYTES {
                return Err(format!(
                    "response body exceeds {MAX_WEB_SETUP_RESPONSE_BYTES} bytes"
                ));
            }
            let text = String::from_utf8_lossy(&bytes);
            Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
        })
    }

    /// One POST: `(status, response.data)`, or `err.message` where axios would
    /// have thrown. A body that does not parse reads as `Value::Null`, which is
    /// what an import 200 with an unparseable body means downstream (an absent
    /// `github_username`), so the status map is untouched.
    fn post(&self, request: &WireRequest) -> Result<(u16, Value), String> {
        use std::io::Read as _;

        let mut call = self
            .client
            .post(&request.url)
            .header(reqwest::header::ACCEPT, AXIOS_DEFAULT_ACCEPT);
        for (name, value) in &request.headers {
            call = call.header(*name, value);
        }
        let body = serde_json::to_string(&request.body).map_err(|error| error.to_string())?;
        let response = call.body(body).send().map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        response
            .take((MAX_WEB_SETUP_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > MAX_WEB_SETUP_RESPONSE_BYTES {
            return Err(format!(
                "response body exceeds {MAX_WEB_SETUP_RESPONSE_BYTES} bytes"
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }
}

/// The `importGithubToken` send arm (`api.ts:71-99`), split out of the
/// transport so the status map is pinned without a socket.
fn import_send_from_post(post: Result<(u16, Value), String>) -> ImportTokenSend {
    match post {
        Ok((status, body)) => ImportTokenSend::Status { status, body },
        Err(message) => ImportTokenSend::Transport { message },
    }
}

/// The `createDefaultEnvironment` send arm (`api.ts:140-167`): the status is
/// all legacy reads (`validateStatus` keeps every status a value).
fn create_send_from_post(post: Result<(u16, Value), String>) -> CreateEnvironmentSend {
    match post {
        Ok((status, _)) => CreateEnvironmentSend::Status(status),
        Err(message) => CreateEnvironmentSend::Transport { message },
    }
}

impl WebSetupTransport for WebSetupHttp {
    fn import_token(&self, request: WireRequest) -> ImportTokenSend {
        import_send_from_post(self.post(&request))
    }

    fn create_environment(&self, request: WireRequest) -> CreateEnvironmentSend {
        create_send_from_post(self.post(&request))
    }
}

/// The Continue branch in one call — `importGithubToken` →
/// `createDefaultEnvironment` (`remote-setup.tsx:127-151`) — returning the
/// string legacy hands to `onDone`.
///
/// Inputs are the facts legacy's two `prepareApiRequest()` calls resolve plus
/// the environments probe: `creds` is
/// [`crate::teleport::prepare_api_request`] over
/// `SlashCredentials::{oauth_token, organization_uuid}` (a failure there is the
/// `not_signed_in` import arm and sends nothing), and `environments` is
/// `fetchEnvironments`' result, whose failure is non-fatal by construction
/// (`api.ts:102-109`). [`upload_github_token`] stays the seam-tested core; this
/// leaf only supplies the sends and legacy's text.
///
/// Named divergence: on success legacy also opens the browser
/// (`remote-setup.tsx:145-146`). No browser opener is reachable from this
/// module, so nothing is opened here and the returned text keeps legacy's
/// `Opened {url}` wording verbatim; the caller may open [`code_web_url`]
/// itself.
pub fn continue_web_setup(
    token: &RedactedGithubToken,
    creds: Result<(String, String), String>,
    environments: Result<Vec<crate::teleport::EnvironmentResource>, String>,
    base_api_url: &str,
    code_url: &str,
    transport: &dyn WebSetupTransport,
) -> String {
    let outcome = upload_github_token(
        token,
        creds,
        environments,
        base_api_url,
        |request| transport.import_token(request),
        |request| transport.create_environment(request),
    );
    continue_web_setup_text(&outcome, code_url)
}

/// The text half of [`continue_web_setup`], for a caller that already holds
/// [`upload_github_token`]'s structured outcome. Both arms are legacy's own
/// strings: [`import_error_message`] for a failed import, [`success_message`]
/// for the connected arm — which is reported even when the best-effort
/// environment creation failed (`:141-151`).
pub fn continue_web_setup_text(outcome: &UploadOutcome, code_url: &str) -> String {
    match outcome {
        UploadOutcome::ImportFailed(error) => import_error_message(error, code_url),
        UploadOutcome::Connected {
            github_username, ..
        } => success_message(github_username.as_deref(), code_url),
    }
}





























































































































































































































































































































































































































































































































































































































































































































































































































































 
