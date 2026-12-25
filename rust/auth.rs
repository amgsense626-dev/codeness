//! Local authentication for the Rust-native `CodeNess` CLI.
//!
//! Three credential paths live here. The verb-surface port made the COMMAND LINE
//! match legacy's, and legacy has no flag for two of the Rust-only entry points,
//! These are Rust-only flags: legacy's `auth login` (`src/main.tsx:4107-4111`)
//! declares none of them. A strictly faithful port therefore refused all three,
//! which broke this CLI's own documented headless login — so they are declared
//! HIDDEN (`AUTH_HIDDEN_LOGIN_FLAGS`): parsed and accepted exactly as the action
//! bodies below expect, while `auth login --help` stays byte-identical to legacy's
//! 400-byte four-option listing and no suggestion text changes.
//!
//! - **Headless refresh-token login** exchanges a refresh token and persists the
//!   result: `auth login --refresh-token TOKEN`, or bare `auth login` with
//!   `CLAUDE_CODE_OAUTH_REFRESH_TOKEN` set.
//! - **Authorization-code login with PKCE** is reached two ways: bare
//!   `auth login` opens the browser and captures the loopback callback, and
//!   `auth login --manual` / `--authorization-code CODE` is the paste variant
//!   for a machine where the browser cannot reach this process.
//! - **`setup-token`** runs the same authorization-code flow in
//!   inference-only/long-lived mode and prints a token instead of storing one.
//!   It is a top-level command with its own argv handling and is unaffected.
//!
//! The credential file the second path writes is consumed by the provider:
//! `SettingsResolver` falls back to `oauth.json`'s access token as an Anthropic
//! bearer credential (`rust/config.rs:423-439`), so a completed login takes
//! effect on the next session without any environment variable.
//!
//! What remains outside this module is legacy's *interactive* login surface:
//! the `/login` Ink dialog, the account-method picker, forced-org validation
//! and the keychain/macOS secure storage. The post-login account bookkeeping
//! (`installOAuthTokens`' profile/subscription fetch, roles fetch, Console
//! API-key creation, `oauthAccount` in global config) now lives below as a
//! loopback-tested wire + storage layer over the Rust-native `oauth.json`'s
//! `account` envelope — see [`OauthAccountInfo`]. The first-token-date fetch
//! that `installOAuthTokens` performs for Claude.ai subscribers has no Rust
//! counterpart and is named as a blocker, not silently skipped.

use std::{
    collections::BTreeSet,
    env, fs,
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli_args::GenericArgs;

/// Legacy `CLAUDE_AI_INFERENCE_SCOPE` (`src/constants/oauth.ts:33`). Presence of
/// this scope is what makes a token a Claude.ai inference token, and therefore
/// what makes the refresh path apply (`src/services/oauth/client.ts:38-40`).
const CLAUDE_AI_INFERENCE_SCOPE: &str = "user:inference";

/// Legacy `CLAUDE_AI_OAUTH_SCOPES` (`src/constants/oauth.ts:45-51`), joined into
/// the `scope` field of a refresh request when the stored token is a Claude.ai
/// one (`src/utils/auth.ts:1535-1542` omits the requested scopes so this default
/// set applies, which lets a refresh pick up newly granted scopes).
const CLAUDE_AI_OAUTH_SCOPES: [&str; 5] = [
    "user:profile",
    CLAUDE_AI_INFERENCE_SCOPE,
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
];

/// Legacy `CONSOLE_OAUTH_SCOPES` (`src/constants/oauth.ts:35-42`) are
/// `org:create_api_key` + `user:profile`; the CLI requests them first so one
/// login can satisfy either account type after the Console → Claude.ai redirect.
///
/// Legacy `ALL_OAUTH_SCOPES` (`src/constants/oauth.ts:56-58`) is the
/// deduplicated union of those two sets. This is the `scope` the authorize URL
/// carries for a normal login (`src/services/oauth/client.ts:81-84`).
/// `setup-token` is the exception: it requests the inference scope alone.
const ALL_OAUTH_SCOPES: [&str; 6] = [
    "org:create_api_key",
    "user:profile",
    CLAUDE_AI_INFERENCE_SCOPE,
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
];

/// Legacy `MANUAL_REDIRECT_URL` (`src/constants/oauth.ts:98`), the redirect the
/// copy-paste login page hands back as `code#state`.
const MANUAL_REDIRECT_URL: &str = "https://platform.claude.com/oauth/code/callback";

/// Legacy `CLAUDE_AI_AUTHORIZE_URL` (`src/constants/oauth.ts:89`).
const DEFAULT_AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";

/// Legacy `PROD_OAUTH_CONFIG.CLIENT_ID` (`src/constants/oauth.ts:99`), which
/// `CLAUDE_CODE_OAUTH_CLIENT_ID` may override exactly as legacy does
/// (`src/constants/oauth.ts:225-231`).
const DEFAULT_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Legacy `PROD_OAUTH_CONFIG.TOKEN_URL` (`src/constants/oauth.ts:91`).
const DEFAULT_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";

/// Legacy `PROD_OAUTH_CONFIG.BASE_API_URL` (`src/constants/oauth.ts:85`).
/// The profile, roles and API-key endpoints are all rooted here.
const DEFAULT_API_BASE_URL: &str = "https://api.anthropic.com";

/// Legacy `OAUTH_BETA_HEADER` (`src/constants/oauth.ts:36`), sent as
/// `anthropic-beta` by the API-key profile fetcher
/// (`src/services/oauth/getOauthProfile.ts:18`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";

/// Legacy `user:profile` scope
/// (`src/constants/oauth.ts:34` `CLAUDE_AI_PROFILE_SCOPE`), gating every
/// profile-scoped endpoint (`hasProfileScope`, `src/utils/auth.ts:1584-1588`).
const PROFILE_SCOPE: &str = "user:profile";

/// Legacy `ALLOWED_OAUTH_BASE_URLS` (`src/constants/oauth.ts:179-183`), verbatim
/// and in legacy's order. The comment above it in the spec states the threat
/// model this list exists to enforce: "Only FedStart/PubSec deployments are
/// permitted to prevent OAuth tokens from being sent to arbitrary endpoints."
///
/// All three are `https://`. That is not incidental to the list's purpose — a
/// cleartext base would send the refresh token the rewritten token URL carries
/// over the wire in the clear — and it is why [`custom_oauth_base`] compares the
/// whole string rather than only its hostname.
const ALLOWED_OAUTH_BASE_URLS: [&str; 3] = [
    "https://beacon.claude-ai.staging.ant.dev",
    "https://claude.fedstart.com",
    "https://claude-staging.fedstart.com",
];

/// Legacy `getOauthConfig()` scope string for a login (`ALL_OAUTH_SCOPES`), and
/// the value callers see when `CLAUDE_CODE_OAUTH_SCOPES` is unset.
fn configured_scopes(inference_only: bool) -> String {
    // Legacy `buildAuthUrl` narrows to the single inference scope for
    // `inferenceOnly` (i.e. `setup-token`) and uses the union otherwise
    // (`src/services/oauth/client.ts:81-84`).
    if inference_only {
        return CLAUDE_AI_INFERENCE_SCOPE.to_owned();
    }
    env::var("CLAUDE_CODE_OAUTH_SCOPES")
        .ok()
        .map(|value| value.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| ALL_OAUTH_SCOPES.join(" "))
}

fn configured_client_id() -> String {
    env::var("CLAUDE_CODE_OAUTH_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OAUTH_CLIENT_ID.to_owned())
}

/// The token endpoint, resolved the way legacy's `getOauthConfig()` resolves
/// `TOKEN_URL` (`src/constants/oauth.ts:198-222`): the custom-base gate runs
/// first and throws on an unapproved value, then an explicit pin wins, then an
/// approved base rewrites the default, then the default stands.
///
/// The gate is checked even when `CLAUDE_CODE_OAUTH_TOKEN_URL` is set, because
/// that is what legacy does: its `throw` sits in `getOauthConfig()` ahead of any
/// per-field override, so *every* consumer of the OAuth config fails on a bad
/// `CLAUDE_CODE_CUSTOM_OAUTH_URL`, not only the ones that would have used it. A
/// pin-only short-circuit would let an operator keep working with a mistyped
/// base and never learn it was rejected.
///
/// Returning `Err` rather than falling back to production is deliberate and is
/// the difference between parity and a footgun: a `FedStart` operator whose
/// mistyped base quietly pointed a real login at `claude.com` would get a token
/// exchanged with Anthropic instead of their `IdP`, with nothing printed to say so.
///
/// The pin is NOT itself narrowed by the allowlist. `CLAUDE_CODE_OAUTH_TOKEN_URL`
/// has no legacy counterpart (measured: 0 hits in `src/`) and exists to make a
/// non-Anthropic `IdP` reachable; gating it would break a working configuration
/// rather than restore a legacy one, which is a product call — see NOTES.
fn configured_token_url() -> Result<String> {
    let custom = custom_oauth_base()?;
    if let Some(value) = env::var("CLAUDE_CODE_OAUTH_TOKEN_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(value);
    }
    match custom {
        Some(base) => Ok(format!("{base}/v1/oauth/token")),
        None => Ok(DEFAULT_TOKEN_URL.to_owned()),
    }
}

/// Legacy's `CLAUDE_CODE_CUSTOM_OAUTH_URL` gate: the value is accepted only after
/// one trailing slash is stripped, and only when the remainder is **exactly** one
/// of [`ALLOWED_OAUTH_BASE_URLS`] — `src/constants/oauth.ts:202-207`,
/// `oauthBaseUrl.replace(/\/$/, '')` then `ALLOWED_OAUTH_BASE_URLS.includes(base)`.
///
/// Two shapes this must refuse, both of which a "simpler" implementation accepts:
///
/// * A **prefix** match — `https://claude.fedstart.com.evil.test` starts with an
///   allowed entry but is not one, and would deliver the refresh token in the
///   token POST body to a host nobody approved. Pinned by
///   [`custom_oauth_base_rejects_lookalike_hosts`].
/// * A **hostname-only** comparison, which would accept
///   `http://claude.fedstart.com` and `https://claude.fedstart.com:8443` and so
///   discard cleartext and port from the threat model the spec's comment states.
///
/// The check is on the whole string, mirroring `Array.prototype.includes` on
/// strings; that is what makes a trailing slash the only tolerated variation.
pub(crate) fn custom_oauth_base() -> Result<Option<String>> {
    let Some(value) = js_truthy_env("CLAUDE_CODE_CUSTOM_OAUTH_URL") else {
        // Legacy's gate is `if (oauthBaseUrl)` — an empty or unset value skips the
        // branch entirely and the production (or staging/local) table stands.
        return Ok(None);
    };
    // `replace(/\/$/, '')` removes ONE trailing slash, so `…com//` is not
    // `…com/` and is not allowed; `strip_suffix` is the same single removal.
    let base = value.strip_suffix('/').unwrap_or(&value).to_string();
    if !ALLOWED_OAUTH_BASE_URLS.contains(&base.as_str()) {
        // Legacy's message verbatim (`src/constants/oauth.ts:205`), period included,
        // because a FedStart operator greps for this string.
        bail!("CLAUDE_CODE_CUSTOM_OAUTH_URL is not an approved endpoint.");
    }
    Ok(Some(base))
}

/// Legacy's other rewritten fields, for the two names this port builds: the
/// authorize destination (`src/constants/oauth.ts:212`, both authorize fields
/// collapse to `${base}/oauth/authorize`) and the paste-flow redirect
/// (`:219`, `${base}/oauth/code/callback`).
fn custom_authorize_url(base: &str) -> String {
    format!("{base}/oauth/authorize")
}

fn custom_manual_redirect_url(base: &str) -> String {
    format!("{base}/oauth/code/callback")
}

/// The authorize destination, in legacy's precedence: an operator pin wins, then
/// an approved custom base's derived `${base}/oauth/authorize`, then the
/// production default. Kept a free function taking the already-gated base so the
/// precedence is testable the way [`configured_scopes`] is — the sibling
/// `code_capture_for` is separated from the flow for the same reason.
fn resolve_authorize_url(custom_base: Option<&str>) -> Result<String> {
    // An operator-set authorize URL is validated before it is printed or opened;
    // the built-in default is a constant and needs no runtime gate. A bad value
    // is an error rather than a silent fall back to production, because quietly
    // pointing a staging login at `claude.com` is worse than failing.
    let resolved = match env::var("CLAUDE_CODE_OAUTH_AUTHORIZE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        Some(value) => validate_oauth_authorize_destination(&value)?.to_string(),
        // No pin: legacy's `${base}/oauth/authorize` for an approved custom base
        // (`src/constants/oauth.ts:211-212`, where CONSOLE_ and CLAUDE_AI_ both
        // collapse onto this one path), else the production default.
        None => match custom_base {
            Some(base) => custom_authorize_url(base),
            None => DEFAULT_AUTHORIZE_URL.to_owned(),
        },
    };
    Ok(resolved)
}

/// The paste-flow `redirect_uri` when no loopback listener and no pin applies:
/// legacy's `MANUAL_REDIRECT_URL`, which its custom-base branch rewrites to
/// `${base}/oauth/code/callback` (`src/constants/oauth.ts:219`). Without the
/// rewrite an approved `FedStart` deployment would authorize against its own `IdP`
/// and then send the user to Anthropic's callback page.
fn resolve_manual_redirect_url(custom_base: Option<&str>) -> String {
    match custom_base {
        Some(base) => custom_manual_redirect_url(base),
        None => MANUAL_REDIRECT_URL.to_owned(),
    }
}

/// Policy for the **authorize** leg — deliberately narrower than
/// [`validate_oauth_endpoint`], and the difference is the point of this function.
///
/// The two legs carry different things, so they need different rules:
///
/// * The **token** leg is an HTTP request *this process makes*, and the request
///   body carries a refresh token or an authorization code plus the PKCE
///   verifier. Getting its destination wrong discloses a credential, so
///   [`validate_oauth_endpoint`] demands TLS (except loopback) and refuses an
///   embedded authority, query and fragment. Both of its `bail!` texts say
///   "OAuth **token** URL" for exactly that reason.
/// * The **authorize** leg is a URL we *hand to a human and to the OS browser
///   opener*. `build_authorize_url` puts the public S256 challenge in it — never
///   the verifier, which appears only in the token POST — so the leg carries no
///   secret, and this process never issues a request to that host.
///
/// Requiring TLS here *unconditionally* would be wrong, for the one case the spec
/// names: legacy's local OAuth setup points the authorize URL at
/// `http://localhost:4000` (`src/constants/oauth.ts:161`) and its Console front at
/// `http://localhost:3000` (`:160`). Both are **loopback by hostname**, which is
/// why the carve-out below is by hostname and not by resolved address. Measured
/// with the `url` crate before writing this: `Url::parse("javascript:alert(1)")`
/// **succeeds** (scheme `javascript`, host `None`) and `query_pairs_mut` appends
/// to it, so `Url::parse` alone gates nothing on this leg; an unchecked
/// `CLAUDE_CODE_OAUTH_AUTHORIZE_URL` reached `rundll32 url,OpenURL <url>`
/// (`browser_command`) with a script: URI as its single argument.
///
/// What is allowed, on purpose: HTTPS to any host, plain HTTP to a loopback
/// hostname, a pre-existing query (measured to be *appended*, so `?prompt=login`
/// survives and the flow's own parameters are added after it rather than replacing
/// it), and a fragment. What is refused: non-web schemes, an empty host, embedded
/// credentials, and cleartext to a non-loopback host.
fn validate_oauth_authorize_destination(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value).context("invalid OAuth authorize URL")?;
    if url.scheme() != "https" && url.scheme() != "http" {
        bail!(
            "OAuth authorize URL must use HTTP or HTTPS, not {}: this URL is opened \
             in a browser, and a non-web scheme would be handed to the system URL \
             handler",
            url.scheme()
        );
    }
    if url.host_str().unwrap_or("").is_empty() {
        bail!("OAuth authorize URL must name a host");
    }
    // Cleartext to a host that is not loopback. The authorize leg does carry
    // material worth refusing it for: the `state` anti-CSRF value and the
    // `redirect_uri`, both of which an on-path attacker who can serve this page
    // can act on. And no configuration this port can point at needs it — see the
    // NOTE below on why that is a measurement and not an assumption.
    if url.scheme() == "http" && !is_loopback_oauth_host(url.host_str().unwrap_or("")) {
        bail!(
            "OAuth authorize URL must use HTTPS (HTTP is allowed only for localhost): \
             this URL is opened in a browser and carries the login's state and \
             redirect_uri, so a cleartext destination exposes both to anything \
             on-path to it"
        );
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("OAuth authorize URL cannot contain credentials");
    }
    Ok(url)
}

/// Legacy `bufferTime` in `isOAuthTokenExpired`
/// (`src/services/oauth/client.ts:349`): 5 minutes.
const OAUTH_EXPIRY_BUFFER_SECS: u64 = 5 * 60;

/// A non-secret tombstone under the native state dir. `auth logout` cannot
/// delete Claude Code's store (it is not ours), so this marker is what makes
/// the next lookup ignore a borrowed upstream sign-in until a new login.
const UPSTREAM_OAUTH_DISABLED_MARKER: &str = "upstream-oauth-disabled";
const UPSTREAM_OAUTH_DISABLED_CONTENTS: &str = "disabled by `codeness auth logout`\n";
pub(crate) const LOGOUT_COMPLETION_MARKER: &str =
    "Claude Code credentials will not be reused until the next CodeNess login.";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    /// True when the Rust provider can resolve an API key or bearer token.
    pub logged_in: bool,
    pub auth_method: String,
    pub api_provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_token_source: Option<String>,
    /// Legacy `auth status --json` subscription tier
    /// (`src/cli/handlers/auth.ts:309-314`): present only for a Claude.ai
    /// OAuth session (`auth_method == "claude.ai"`), else absent. The Rust
    /// inspect path never fabricates a tier — a Rust-native `oauth.json`
    /// leaves it `None` (the profile fetch that populates it in legacy is
    /// unported) while a record carried in by older tooling round-trips it.
    /// Non-secret metadata, so printing it cannot leak credential contents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_type: Option<String>,
    /// Whether an OAuth bearer credential is resolvable for the Rust provider,
    /// from the environment, native `oauth.json`, or an allowed upstream Claude
    /// Code record. A false here means "no usable OAuth credential right now",
    /// not "the OAuth flow is unsupported" — `auth login --manual` and
    /// `auth login --refresh-token` both work and flip this to true on success.
    pub oauth_supported: bool,
    pub persistent_credentials: bool,
    pub config_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderInfo {
    format: String,
    api_key_env: Option<String>,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct StoredOAuth {
    // Legacy `OAuthTokens` (`src/services/oauth/types.ts:1-6`) is camelCase
    // (`accessToken`/`refreshToken`/`expiresAt` in **milliseconds**). The
    // aliases below let a restored legacy-shaped record in `~/.codeness`
    // be read; serialisation stays snake_case so new writes are unchanged.
    // This does not read `.credentials.json` — the file must already be
    // the Rust-native `oauth.json`.
    #[serde(alias = "accessToken")]
    access_token: String,
    #[serde(alias = "refreshToken", skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(
        default,
        alias = "expiresAt",
        deserialize_with = "crate::config::deserialize_expires_at",
        skip_serializing_if = "Option::is_none"
    )]
    expires_at: Option<u64>,
    #[serde(default, deserialize_with = "crate::config::deserialize_scopes")]
    scopes: Vec<String>,
    /// `oauthTokens.subscriptionType` (`src/utils/auth.ts:1666-1681`). The
    /// Rust login path never writes this — the profile fetch that populates
    /// it in legacy is unported — so a Rust-native record leaves it `None`
    /// and [`stored_subscriber_flags`] reports a non-enterprise subscriber.
    /// The field exists so a record that DOES carry it (older tooling, a
    /// restored legacy file) round-trips and gates retries correctly.
    #[serde(
        default,
        alias = "subscriptionType",
        skip_serializing_if = "Option::is_none"
    )]
    subscription_type: Option<String>,
    #[serde(
        default,
        alias = "rateLimitTier",
        skip_serializing_if = "Option::is_none"
    )]
    rate_limit_tier: Option<String>,
    /// The `account` envelope: legacy `AccountInfo`
    /// (`src/utils/config.ts:161-174`), written through `storeOAuthAccountInfo`
    /// (`src/services/oauth/client.ts:528-577`) into the global config's
    /// `oauthAccount` (`:248`). Rust persists the same shape inside
    /// `oauth.json` under `account`, which is the record
    /// `commands::stored_account_field` already reads; legacy keeps it in a
    /// separate global-config file, and this port intentionally has one
    /// credential file rather than awaiting a global-config migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<OauthAccountInfo>,
}

impl std::fmt::Debug for StoredOAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StoredOAuth")
            .field("access_token", &redacted_presence(&self.access_token))
            .field(
                "refresh_token",
                &self
                    .refresh_token
                    .as_deref()
                    .map_or("<absent>", redacted_presence),
            )
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("subscription_type", &self.subscription_type)
            .field("rate_limit_tier", &self.rate_limit_tier)
            .field("account", &self.account)
            .finish()
    }
}

impl Drop for StoredOAuth {
    fn drop(&mut self) {
        let _ = credential_document::ZeroizingString::new(std::mem::take(&mut self.access_token));
        if let Some(refresh_token) = self.refresh_token.take() {
            let _ = credential_document::ZeroizingString::new(refresh_token);
        }
    }
}

/// Where an OAuth record came from. The native store stays writable; an
/// upstream record is read-only input to the request/refresh paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OAuthProvenance {
    NativeOauthJson,
    ClaudeCodeOauthJson,
    ClaudeCodeCredentialsJson,
}

impl OAuthProvenance {
    fn label(self) -> &'static str {
        match self {
            Self::NativeOauthJson => "Rust oauth.json",
            Self::ClaudeCodeOauthJson | Self::ClaudeCodeCredentialsJson => "Claude Code oauth",
        }
    }

    fn is_upstream(self) -> bool {
        !matches!(self, Self::NativeOauthJson)
    }
}

#[derive(Clone)]
struct LocatedOAuth {
    record: StoredOAuth,
    provenance: OAuthProvenance,
}

fn redacted_presence(value: &str) -> &'static str {
    if value.is_empty() {
        "<empty>"
    } else {
        "<redacted>"
    }
}

/// Legacy `AccountInfo` (`src/utils/config.ts:161-174`). Field for field in
/// legacy's camelCase, because the readers
/// (`commands::stored_account_field`) accept that spelling and legacy
/// transcripts already carry it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OauthAccountInfo {
    pub account_uuid: String,
    pub email_address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_extra_usage_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_created_at: Option<String>,
}

/// Dispatches `codeness auth` exactly as commander 13.1.0 dispatches the
/// `auth` command tree legacy builds at `src/main.tsx:4106-4141`.
///
/// The parse is NOT here: `parse_auth_args` reproduces commander's grammar and
/// returns either a help request, a "no verb" help request, or a parsed verb
/// invocation whose `raw` tail is then handed to the existing action bodies
/// (`status_command`, `login_command`, `logout_command`), which still do their
/// own option scanning. That split is deliberate — the actions own behaviour,
/// this owns the bytes on stdout/stderr and the exit code — but the actions'
/// own "unknown option" bail can no longer be reached for anything this parser
/// rejects, because rejecting is what it does first.
pub fn command(args: &GenericArgs) -> Result<()> {
    match parse_auth_args(&args.args) {
        Ok(AuthVerb::NoVerb) => {
            // `auth` with nothing after it: commander has no action handler on
            // the `auth` command itself, so it prints its own help to STDERR and
            // exits 1 (`command.js:1563` → `help({error: true})`). Measured as
            // 338 bytes on stderr, 0 on stdout, rc 1 — the parent help is the
            // ONLY help text this CLI writes to stderr without an `error:` line
            // in front of it, and it is the reason the bytes must not be shared
            // with the rc=0 path below.
            eprint!("{}", auth_parent_help(AUTH_PROGRAM_NAME));
            std::process::exit(1);
        }
        Ok(AuthVerb::Help(verb)) => {
            let text = match verb {
                Some(verb) => AuthVerbSpec::find(verb)
                    .unwrap_or_else(|| unreachable!("Help only ever carries a known verb"))
                    .help_text(AUTH_PROGRAM_NAME),
                None => auth_parent_help(AUTH_PROGRAM_NAME),
            };
            print!("{text}");
            Ok(())
        }
        Ok(AuthVerb::Invoke(invocation)) => match invocation.verb {
            "status" => status_command(&invocation.raw),
            "login" => login_command(&invocation.raw),
            "logout" => logout_command(&invocation.raw),
            other => unreachable!("parse_auth_args only yields verbs in AUTH_VERBS ({other})"),
        },
        Err(error) => {
            eprintln!("{}", error.message());
            std::process::exit(1);
        }
    }
}

pub fn setup_token_command(args: &GenericArgs) -> Result<()> {
    let mut authorization_code = None;
    let mut index = 0;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--authorization-code" => {
                index += 1;
                authorization_code = Some(
                    args.args
                        .get(index)
                        .context("--authorization-code requires a value")?
                        .clone(),
                );
            }
            value => bail!(
                "usage: codeness setup-token [--authorization-code CODE] (unknown option {value})"
            ),
        }
        index += 1;
    }
    manual_login_with_mode(authorization_code, true)
}

fn status_command(args: &[String]) -> Result<()> {
    let mut text = false;
    let mut json = false;
    for argument in args {
        match argument.as_str() {
            "--text" => text = true,
            "--json" => json = true,
            value => bail!("usage: codeness auth status [--json|--text] (unknown option {value})"),
        }
    }
    if text && json {
        bail!("codeness auth status: --json and --text cannot be combined");
    }

    let status = inspect()?;
    if text {
        print_text(&status);
    } else {
        print!("{}", legacy_auth_status_json(&status)?);
    }

    // Match the old command's non-zero status when no usable Rust credential
    // exists, while still allowing callers to inspect OAuth/env diagnostics.
    if !status.logged_in {
        // `auth status` is useful as a diagnostic even when unauthenticated.
        // Returning success makes it safe for shell probes and mirrors
        // `doctor`; callers can use `loggedIn` for the actual state.
    }
    Ok(())
}

/// The exact stdout payload of legacy `auth status` / `auth status --json`
/// (`src/cli/handlers/auth.ts:293-317`): a compact object with `loggedIn`,
/// `authMethod`, `apiProvider`, `apiKeySource` only when an API key resolves,
/// and the four account keys only on the `claude.ai` arm. The trailing newline
/// is included because legacy writes `jsonStringify(out, null, 2) + '\n'`.
///
/// The Rust-only diagnostics (`oauthTokenSource`, `oauthSupported`,
/// `persistentCredentials`, `configDir`) are deliberately absent: legacy has
/// no flag or mode that emits them, so this is the Rust extension being
/// removed rather than a legacy surface being hidden.
fn legacy_auth_status_json(status: &AuthStatus) -> Result<String> {
    let provider = LegacyApiProvider::from_env();
    let auth_method = legacy_auth_method(status, provider);
    let mut output = serde_json::Map::new();
    output.insert(
        "loggedIn".to_owned(),
        serde_json::Value::Bool(status.logged_in || provider != LegacyApiProvider::FirstParty),
    );
    output.insert(
        "authMethod".to_owned(),
        serde_json::Value::String(auth_method.clone()),
    );
    output.insert(
        "apiProvider".to_owned(),
        serde_json::Value::String(provider.name().to_owned()),
    );
    // Legacy reports `getApiKeySource()` only when that is what authenticated
    // the session. With an OAuth token present the key source is not printed,
    // even if an API key also sits in the environment (`auth.ts:293-317`;
    // measured: ANTHROPIC_AUTH_TOKEN → 85 B, 3 keys).
    if auth_method == "api_key"
        && let Some(source) = &status.api_key_source
    {
        output.insert(
            "apiKeySource".to_owned(),
            serde_json::Value::String(source.clone()),
        );
    }
    if auth_method == "claude.ai" {
        // Legacy attaches these to the claude.ai arm only (`auth.ts:309-314`),
        // reading the stored OAuth account (`getOauthAccountInfo`) and
        // `getSubscriptionType()`, each with a `null` fallback.
        let stored = config_dir()
            .ok()
            .and_then(|dir| read_stored_oauth(&dir).ok());
        let account = stored.as_ref().and_then(|record| record.account.as_ref());
        let optional = |value: Option<&String>| {
            value.map_or(serde_json::Value::Null, |text| {
                serde_json::Value::String(text.clone())
            })
        };
        output.insert(
            "email".to_owned(),
            optional(account.map(|info| &info.email_address)),
        );
        output.insert(
            "orgId".to_owned(),
            optional(account.and_then(|info| info.organization_uuid.as_ref())),
        );
        output.insert(
            "orgName".to_owned(),
            optional(account.and_then(|info| info.organization_name.as_ref())),
        );
        output.insert(
            "subscriptionType".to_owned(),
            match status.subscription_type.as_ref() {
                Some(tier) => serde_json::Value::String(tier.clone()),
                None => serde_json::Value::Null,
            },
        );
    }
    let mut rendered = crate::json::to_string_pretty_js(&serde_json::Value::Object(output), 2)?;
    rendered.push('\n');
    Ok(rendered)
}

/// Legacy's `authMethod` ladder (`src/cli/handlers/auth.ts:246-260`), mapped
/// onto the credential state [`inspect`] reports. Legacy checks the token
/// source before the API key, so a machine carrying both is `oauth_token`
/// here too even though [`AuthStatus::auth_method`] (the standalone status
/// vocabulary) names the API key first.
fn legacy_auth_method(status: &AuthStatus, provider: LegacyApiProvider) -> String {
    if provider != LegacyApiProvider::FirstParty {
        return "third_party".to_owned();
    }
    if let Some(source) = status.oauth_token_source.as_deref() {
        // `inspect` names the Rust store where legacy's claude.ai keychain
        // token would be; the claude.ai records are the stored subscriber.
        return if matches!(source, "Rust oauth.json" | "Claude Code oauth") {
            "claude.ai".to_owned()
        } else {
            "oauth_token".to_owned()
        };
    }
    if status.api_key_source.is_some() {
        return "api_key".to_owned();
    }
    if status.auth_method == "stored_credentials" {
        return "claude.ai".to_owned();
    }
    "none".to_owned()
}

/// `getAPIProvider()` (`src/utils/model/providers.ts:6-14`).
///
/// Deliberately not [`AuthStatus::api_provider`]: that field is this CLI's
/// `api_format` (`anthropic`/`openai`/…), while the legacy property table's
/// provider is selected only by the `CLAUDE_CODE_USE_*` variables. The two
/// dimensions are independent, and `--json` keeps reporting the former.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyApiProvider {
    FirstParty,
    Bedrock,
    Vertex,
    Foundry,
}

impl LegacyApiProvider {
    /// `getAPIProvider()`'s JSON spelling (`src/utils/model/providers.ts:6-14`).
    fn name(self) -> &'static str {
        match self {
            Self::FirstParty => "firstParty",
            Self::Bedrock => "bedrock",
            Self::Vertex => "vertex",
            Self::Foundry => "foundry",
        }
    }

    fn from_env() -> Self {
        if crate::config::env_truthy("CLAUDE_CODE_USE_BEDROCK") {
            Self::Bedrock
        } else if crate::config::env_truthy("CLAUDE_CODE_USE_VERTEX") {
            Self::Vertex
        } else if crate::config::env_truthy("CLAUDE_CODE_USE_FOUNDRY") {
            Self::Foundry
        } else {
            Self::FirstParty
        }
    }

    /// `providerLabel` (`src/utils/status.tsx:244-248`). `None` is legacy's
    /// first-party case, which omits the `API provider` row entirely.
    fn label(self) -> Option<&'static str> {
        match self {
            Self::FirstParty => None,
            Self::Bedrock => Some("AWS Bedrock"),
            Self::Vertex => Some("Google Vertex AI"),
            Self::Foundry => Some("Microsoft Foundry"),
        }
    }
}

/// One row of the legacy property table before the handler's filter/format
/// pass (`src/cli/handlers/auth.ts:262-284`). `label: None` is legacy's
/// label-less row (`AWS auth skipped`, …), printed as the bare value.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthTextProperty {
    label: Option<&'static str>,
    value: String,
}

/// The fields `buildAccountProperties()` (`src/utils/status.tsx:200-239`)
/// reads from `getAccountInformation()` (`src/utils/auth.ts:1867-1910`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextAccountInfo {
    subscription: Option<String>,
    token_source: Option<String>,
    api_key_source: Option<String>,
    organization: Option<String>,
    email: Option<String>,
}

/// The account half of the table from this CLI's credential state.
///
/// `getAccountInformation()` is first-party only (the caller passes `None` for
/// a third-party provider). Its subscription/token split is:
/// * a Claude.ai subscriber gets `Login method`, and no `Auth token`;
/// * every other active token gets `Auth token`;
/// * organization/email are attached only to a Claude.ai login, which here is
///   the stored-subscriber arm (the Rust provider has no `/login managed key`).
///   `IS_DEMO` hides both in the builder, not here.
fn text_account_info(status: &AuthStatus, stored: Option<&StoredOAuth>) -> TextAccountInfo {
    let stored_credential = status.auth_method == "stored_credentials";
    let subscriber = stored_credential && stored_claude_ai_token(stored);
    let mut info = TextAccountInfo {
        api_key_source: status.api_key_source.clone(),
        ..Default::default()
    };
    if subscriber {
        info.subscription = Some(subscription_name(status.subscription_type.as_deref()));
        if let Some(account) = stored.and_then(|record| record.account.as_ref()) {
            info.organization = account
                .organization_name
                .clone()
                .filter(|value| !value.is_empty());
            info.email = Some(account.email_address.clone()).filter(|value| !value.is_empty());
        }
    } else if !stored_credential {
        info.token_source = status.oauth_token_source.clone().map(|source| {
            // `inspect` names the Rust store where legacy's `getAuthTokenSource`
            // would report the claude.ai login; the property table is a legacy
            // surface, so use legacy's name when the record is a Claude.ai
            // inference token.
            if matches!(source.as_str(), "Rust oauth.json" | "Claude Code oauth")
                && stored_claude_ai_token(stored)
            {
                "claude.ai".to_owned()
            } else {
                source
            }
        });
    }
    info
}

/// `buildAccountProperties()` (`src/utils/status.tsx:200-239`), in legacy's
/// row order: `Login method`, `Auth token`, `API key`, `Organization`, `Email`.
fn account_properties(account: Option<&TextAccountInfo>, demo: bool) -> Vec<AuthTextProperty> {
    let mut properties = Vec::new();
    let Some(account) = account else {
        return properties;
    };
    if let Some(subscription) = &account.subscription {
        properties.push(AuthTextProperty {
            label: Some("Login method"),
            value: format!("{subscription} Account"),
        });
    }
    if let Some(token_source) = &account.token_source {
        properties.push(AuthTextProperty {
            label: Some("Auth token"),
            value: token_source.clone(),
        });
    }
    if let Some(api_key_source) = &account.api_key_source {
        properties.push(AuthTextProperty {
            label: Some("API key"),
            value: api_key_source.clone(),
        });
    }
    // `if (accountInfo.organization && !process.env.IS_DEMO)` — a non-empty
    // IS_DEMO hides both sensitive rows.
    if !demo {
        if let Some(organization) = &account.organization
            && !organization.is_empty()
        {
            properties.push(AuthTextProperty {
                label: Some("Organization"),
                value: organization.clone(),
            });
        }
        if let Some(email) = &account.email
            && !email.is_empty()
        {
            properties.push(AuthTextProperty {
                label: Some("Email"),
                value: email.clone(),
            });
        }
    }
    properties
}

/// `getProxyUrl()` (`src/utils/proxy.ts:64-66`): lowercase variants win over
/// uppercase, in this order.
fn proxy_url_from(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"]
        .into_iter()
        .find_map(lookup)
}

/// The non-empty environment value, matching JavaScript truthiness for
/// `process.env.X` (`""` is falsy, whitespace is not).
fn js_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// True when `CLAUDE_CODE_CLIENT_CERT`/`CLAUDE_CODE_CLIENT_KEY` name a file
/// that `readFileSync` would accept with non-empty contents.
///
/// Legacy's `getMTLSConfig()` (`src/utils/mtls.ts:23-73`) loads the file and
/// the builder additionally requires the loaded value to be truthy, so an
/// unreadable or empty file removes that row while leaving the other one.
fn readable_nonempty_env_file(name: &str) -> Option<String> {
    let path = js_env(name)?;
    readable_nonempty_file(Path::new(&path)).then_some(path)
}

fn readable_nonempty_file(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    read_nonempty_byte(&mut file)
}

fn read_nonempty_byte(reader: &mut impl Read) -> bool {
    let mut byte = [0u8; 1];
    matches!(reader.read(&mut byte), Ok(1))
}

/// `buildAPIProviderProperties()` (`src/utils/status.tsx:240-353`), in
/// legacy's row order. Provider rows are followed by the proxy/CA/mTLS rows
/// shared by every provider.
fn api_provider_properties(provider: LegacyApiProvider) -> Vec<AuthTextProperty> {
    let row = |label: Option<&'static str>, value: String| AuthTextProperty { label, value };
    let mut properties = Vec::new();
    if let Some(label) = provider.label() {
        properties.push(row(Some("API provider"), label.to_owned()));
    }
    match provider {
        LegacyApiProvider::FirstParty => {
            if let Some(base_url) = js_env("ANTHROPIC_BASE_URL") {
                properties.push(row(Some("API base URL"), base_url));
            }
        }
        LegacyApiProvider::Bedrock => {
            if let Some(base_url) = js_env("BEDROCK_BASE_URL") {
                properties.push(row(Some("Bedrock base URL"), base_url));
            }
            let region = js_env("AWS_REGION")
                .or_else(|| js_env("AWS_DEFAULT_REGION"))
                .unwrap_or_else(|| "us-east-1".to_owned());
            properties.push(row(Some("AWS region"), region));
            if crate::config::env_truthy("CLAUDE_CODE_SKIP_BEDROCK_AUTH") {
                properties.push(row(None, "AWS auth skipped".to_owned()));
            }
        }
        LegacyApiProvider::Vertex => {
            if let Some(base_url) = js_env("VERTEX_BASE_URL") {
                properties.push(row(Some("Vertex base URL"), base_url));
            }
            if let Some(project) = js_env("ANTHROPIC_VERTEX_PROJECT_ID") {
                properties.push(row(Some("GCP project"), project));
            }
            let region = js_env("CLOUD_ML_REGION").unwrap_or_else(|| "us-east5".to_owned());
            properties.push(row(Some("Default region"), region));
            if crate::config::env_truthy("CLAUDE_CODE_SKIP_VERTEX_AUTH") {
                properties.push(row(None, "GCP auth skipped".to_owned()));
            }
        }
        LegacyApiProvider::Foundry => {
            if let Some(base_url) = js_env("ANTHROPIC_FOUNDRY_BASE_URL") {
                properties.push(row(Some("Microsoft Foundry base URL"), base_url));
            }
            if let Some(resource) = js_env("ANTHROPIC_FOUNDRY_RESOURCE") {
                properties.push(row(Some("Microsoft Foundry resource"), resource));
            }
            if crate::config::env_truthy("CLAUDE_CODE_SKIP_FOUNDRY_AUTH") {
                properties.push(row(None, "Microsoft Foundry auth skipped".to_owned()));
            }
        }
    }
    if let Some(proxy_url) = proxy_url_from(js_env) {
        properties.push(row(Some("Proxy"), proxy_url));
    }
    if let Some(ca) = js_env("NODE_EXTRA_CA_CERTS") {
        properties.push(row(Some("Additional CA cert(s)"), ca));
    }
    if let Some(cert) = readable_nonempty_env_file("CLAUDE_CODE_CLIENT_CERT") {
        properties.push(row(Some("mTLS client cert"), cert));
    }
    if let Some(key) = readable_nonempty_env_file("CLAUDE_CODE_CLIENT_KEY") {
        properties.push(row(Some("mTLS client key"), key));
    }
    properties
}

/// `isRunningOnHomespace()` (`src/utils/envUtils.ts:118-123`), which suppresses
/// the `CODENESS_API_KEY` fallback row.
fn is_running_on_homespace() -> bool {
    env::var("USER_TYPE").is_ok_and(|value| value == "ant")
        && crate::config::env_truthy("COO_RUNNING_ON_HOMESPACE")
}

/// `authStatus({text:true})`'s print pass
/// (`src/cli/handlers/auth.ts:262-292`), reproduced as lines rather than
/// writes so the oracle can replay it.
///
/// `logged_in` is legacy's credential test (`hasToken || apiKeySource !==
/// 'none' || hasApiKeyEnvVar || using3P`), NOT "the table has rows": proxy,
/// CA and mTLS rows exist for an unauthenticated session too, and legacy still
/// appends the `Not logged in` line after them.
fn legacy_auth_status_lines(
    status: &AuthStatus,
    account: Option<&TextAccountInfo>,
    provider: LegacyApiProvider,
) -> Vec<String> {
    // `getAccountInformation()` returns `undefined` for every third-party
    // provider (`src/utils/auth.ts:1868-1872`), so account rows disappear there
    // even when a stored OAuth account is present.
    let account = (provider == LegacyApiProvider::FirstParty)
        .then_some(account)
        .flatten();
    let demo = env::var("IS_DEMO").is_ok_and(|value| !value.is_empty());
    let mut properties = account_properties(account, demo);
    properties.extend(api_provider_properties(provider));

    let mut lines = Vec::new();
    for property in &properties {
        if property.value == "none" {
            continue;
        }
        lines.push(match property.label {
            Some(label) => format!("{label}: {}", property.value),
            None => property.value.clone(),
        });
    }

    let has_auth_property = properties.iter().any(|property| property.value != "none");
    let has_api_key_env_var = js_env("CODENESS_API_KEY").is_some() && !is_running_on_homespace();
    if !has_auth_property && has_api_key_env_var {
        lines.push("API key: CODENESS_API_KEY".to_owned());
    }
    let logged_in =
        status.logged_in || provider != LegacyApiProvider::FirstParty || has_api_key_env_var;
    if !logged_in {
        lines.push("Not logged in. Run 'codeness auth login' to authenticate.".to_owned());
    }
    lines
}

fn print_text(status: &AuthStatus) {
    let provider = LegacyApiProvider::from_env();
    let stored = config_dir()
        .ok()
        .and_then(|dir| read_stored_oauth(&dir).ok());
    let account = (provider == LegacyApiProvider::FirstParty)
        .then(|| text_account_info(status, stored.as_ref()));
    for line in legacy_auth_status_lines(status, account.as_ref(), provider) {
        println!("{line}");
    }
}

fn request_refresh_token_body(refresh_token: &str, scope: &str) -> Result<serde_json::Value> {
    validate_oauth_token_value(refresh_token, "refresh_token")?;
    if scope.len() > MAX_OAUTH_SCOPES_BYTES {
        bail!("requested OAuth scope exceeded the {MAX_OAUTH_SCOPES_BYTES}-byte limit");
    }
    let token_url = configured_token_url()?;
    let endpoint = validate_oauth_endpoint(&token_url)?;
    let response = reqwest::blocking::Client::builder()
        // Never replay refresh credentials at a redirected endpoint.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(OAUTH_TOKEN_TIMEOUT_SECS))
        .build()?
        .post(endpoint)
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": configured_client_id(),
            "scope": scope,
        }))
        .send()
        .context("OAuth token refresh request failed")?;
    let (status, body) = read_oauth_json_response(response)?;
    if !status.is_success() {
        let message = oauth_endpoint_error_message(&body, "token refresh failed");
        bail!(
            "OAuth token refresh failed (HTTP {status}): {message}. Check your network connection and verify your refresh token."
        );
    }
    Ok(body)
}

fn login_command(args: &[String]) -> Result<()> {
    let mut refresh_token = None;
    let mut manual = false;
    let mut authorization_code = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--refresh-token" => {
                index += 1;
                refresh_token = Some(
                    args.get(index)
                        .context("--refresh-token requires a value")?
                        .clone(),
                );
            }
            "--manual" => manual = true,
            "--authorization-code" => {
                index += 1;
                authorization_code = Some(
                    args.get(index)
                        .context("--authorization-code requires a value")?
                        .clone(),
                );
                manual = true;
            }
            value => {
                bail!(
                    "usage: codeness auth login [--manual] [--authorization-code CODE] [--refresh-token TOKEN] (unknown option {value})"
                )
            }
        }
        index += 1;
    }
    if manual {
        return manual_login_capture(authorization_code, false, true);
    }
    let refresh_token = refresh_token.or_else(|| env::var("CLAUDE_CODE_OAUTH_REFRESH_TOKEN").ok());
    let Some(refresh_token) = refresh_token else {
        // No credential to exchange headlessly, so this is the ordinary "sign in"
        // case: legacy's `/login` opens the browser PKCE flow, and so does this.
        // The ordering matters — an operator with `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`
        // exported keeps the documented headless path (README "auth login
        // --refresh-token … from the flag or CLAUDE_CODE_OAUTH_REFRESH_TOKEN"),
        // and only a machine with nothing set reaches a browser.
        return manual_login_capture(None, false, false);
    };
    let scopes = env::var("CLAUDE_CODE_OAUTH_SCOPES").unwrap_or_else(|_| {
        "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
            .to_owned()
    });
    let body = request_refresh_token_body(&refresh_token, &scopes)?;
    let stored = stored_oauth_from_token_response(&body, Some(&refresh_token), &scopes)?;
    let mut stored = attach_profile_and_roles(&stored, Some(&body))?;
    if !should_use_claude_ai_auth(&stored.scopes) {
        attach_created_api_key(&mut stored)?;
    }
    persist_oauth(&stored)?;
    println!("Login successful.");
    Ok(())
}

/// Legacy `expiresIn` for `setup-token` (`src/components/ConsoleOAuthFlow.tsx:361`):
/// one year, requested as the `snake_case` `expires_in` field of the token POST
/// (`src/services/oauth/client.ts:126-127`), *not* a camelCase body key.
const SETUP_TOKEN_EXPIRES_IN_SECS: u64 = 365 * 24 * 60 * 60;

/// Resolve the API base the account-info half dials: a Rust-only pin wins,
/// then legacy's allowlisted custom base, then the production default.
/// `CLAUDE_CODE_OAUTH_API_BASE_URL` has no legacy counterpart (measured: 0
/// hits in `src/`) and exists so a loopback fixture can stand in for
/// `api.anthropic.com`.
pub(crate) fn configured_api_base_url() -> Result<String> {
    if let Some(value) = env::var("CLAUDE_CODE_OAUTH_API_BASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(value.trim_end_matches('/').to_owned());
    }
    match custom_oauth_base()? {
        Some(base) => Ok(base),
        None => Ok(DEFAULT_API_BASE_URL.to_owned()),
    }
}

/// Legacy `parseScopes` (`src/services/oauth/client.ts:42-44`):
/// `scopeString?.split(' ').filter(Boolean) ?? []`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_scopes(scope_string: Option<&str>) -> Vec<String> {
    scope_string
        .unwrap_or_default()
        .split(' ')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Legacy `hasProfileScope` (`src/utils/auth.ts:1584-1588`).
fn has_profile_scope(scopes: &[String]) -> bool {
    scopes.iter().any(|scope| scope == PROFILE_SCOPE)
}

/// `getOrganizationUUID`'s credential-local leg
/// (`src/services/oauth/client.ts:426-432`): the `oauthAccount` record.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn organization_uuid_from(stored: &StoredOAuth) -> Option<String> {
    stored
        .account
        .as_ref()
        .and_then(|account| account.organization_uuid.clone())
        .filter(|value| !value.trim().is_empty())
}

/// The org-type → subscription switch inside legacy `fetchProfileInfo`
/// (`src/services/oauth/client.ts:369-387`).
fn subscription_type_from_org_type(org_type: Option<&str>) -> Option<String> {
    match org_type {
        Some("claude_max") => Some("max".to_owned()),
        Some("claude_pro") => Some("pro".to_owned()),
        Some("claude_enterprise") => Some("enterprise".to_owned()),
        Some("claude_team") => Some("team".to_owned()),
        _ => None,
    }
}

/// The fields `fetchProfileInfo` derives (`client.ts:355-420`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProfileDerived {
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
    account: OauthAccountInfo,
}

/// The pure half of `fetchProfileInfo` (`client.ts:355-420`) over one raw
/// `/api/oauth/profile` document.
fn profile_derived_from_raw(profile: &serde_json::Value) -> Option<ProfileDerived> {
    let account = profile.get("account")?;
    let organization = profile.get("organization")?;
    let account_uuid = account.get("uuid")?.as_str().filter(|v| !v.is_empty())?;
    let email_address = account.get("email")?.as_str().filter(|v| !v.is_empty())?;
    let organization_uuid = organization
        .get("uuid")
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())?;
    let string = |value: Option<&serde_json::Value>| {
        value.and_then(serde_json::Value::as_str).map(str::to_owned)
    };
    Some(ProfileDerived {
        subscription_type: subscription_type_from_org_type(
            organization
                .get("organization_type")
                .and_then(serde_json::Value::as_str),
        ),
        rate_limit_tier: string(organization.get("rate_limit_tier")),
        account: OauthAccountInfo {
            account_uuid: account_uuid.to_owned(),
            email_address: email_address.to_owned(),
            organization_uuid: Some(organization_uuid.to_owned()),
            organization_name: None,
            organization_role: None,
            workspace_role: None,
            display_name: string(account.get("display_name")).filter(|v| !v.is_empty()),
            has_extra_usage_enabled: organization
                .get("has_extra_usage_enabled")
                .and_then(serde_json::Value::as_bool),
            billing_type: string(organization.get("billing_type")),
            account_created_at: string(account.get("created_at")),
            subscription_created_at: string(organization.get("subscription_created_at")),
        },
    })
}

/// Legacy `refreshOAuthToken`'s profile gate (`client.ts:187-211`).
fn profile_already_complete(stored: &StoredOAuth) -> bool {
    stored.account.as_ref().is_some_and(|account| {
        account.billing_type.is_some()
            && account.account_created_at.is_some()
            && account.subscription_created_at.is_some()
    }) && stored.subscription_type.is_some()
        && stored.rate_limit_tier.is_some()
}

/// Whether `populateOAuthAccountInfoIfNeeded` (`client.ts:462-526`) has
/// anything to do (`client.ts:488-498`).
fn account_info_needs_populating(stored: &StoredOAuth, subscriber: bool) -> bool {
    !(stored.account.as_ref().is_some_and(|account| {
        account.billing_type.is_some()
            && account.account_created_at.is_some()
            && account.subscription_created_at.is_some()
    })) && subscriber
        && has_profile_scope(&stored.scopes)
}

/// `storeOAuthAccountInfo`'s content compare (`client.ts:559-576`).
fn account_already_stored(stored: &StoredOAuth, account: &OauthAccountInfo) -> bool {
    stored.account.as_ref() == Some(account)
}

/// One `/api/oauth/profile` GET (`src/services/oauth/getOauthProfile.ts:37-53`):
/// every failure is swallowed into `None`, never an error.
fn fetch_profile_from_token_with_base(
    access_token: &str,
    api_base: &str,
) -> Option<serde_json::Value> {
    if access_token.trim().is_empty() {
        return None;
    }
    let endpoint = validate_oauth_endpoint(&format!("{api_base}/api/oauth/profile")).ok()?;
    let response = reqwest::blocking::Client::builder()
        // Never replay Bearer credentials at a redirected endpoint.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()?
        .get(endpoint)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Content-Type", "application/json")
        .send()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let content_length = response.content_length();
    let body = read_limited_body(
        response,
        content_length,
        MAX_OAUTH_RESPONSE_BYTES,
        "OAuth profile endpoint",
    )
    .ok()?;
    serde_json::from_slice(&body).ok()
}

/// [`fetch_profile_from_token_with_base`] over [`configured_api_base_url`].
fn fetch_profile_from_token(access_token: &str) -> Option<serde_json::Value> {
    let api_base = configured_api_base_url().ok()?;
    fetch_profile_from_token_with_base(access_token, &api_base)
}

/// `fetchAndStoreUserRoles` (`client.ts:276-309`).
fn fetch_and_store_user_roles_with_base(stored: &mut StoredOAuth, api_base: &str) -> Result<()> {
    let endpoint = validate_oauth_endpoint(&format!("{api_base}/api/oauth/claude_cli/roles"))?;
    let response = reqwest::blocking::Client::builder()
        // Never replay Bearer credentials at a redirected endpoint.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()?
        .get(endpoint)
        .header("Authorization", format!("Bearer {}", stored.access_token))
        .send()
        .context("OAuth roles request failed")?;
    if !response.status().is_success() {
        bail!(
            "Failed to fetch user roles (HTTP {}): the server rejected the request. Your login may have expired; run 'codeness auth login' again, or check your network connection.",
            response.status().as_str()
        );
    }
    let content_length = response.content_length();
    let raw_body = read_limited_body(
        response,
        content_length,
        MAX_OAUTH_RESPONSE_BYTES,
        "OAuth roles endpoint",
    )?;
    let body: serde_json::Value =
        serde_json::from_slice(&raw_body).context("OAuth roles endpoint returned invalid JSON")?;
    let Some(account) = stored.account.as_mut() else {
        bail!("OAuth account information not found in config");
    };
    let string = |key: &str| {
        body.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    account.organization_role = string("organization_role");
    account.workspace_role = string("workspace_role");
    account.organization_name = string("organization_name");
    Ok(())
}

/// `createAndStoreApiKey`'s wire half (`client.ts:311-342`).
fn create_api_key_with_base(access_token: &str, api_base: &str) -> Result<String> {
    let endpoint =
        validate_oauth_endpoint(&format!("{api_base}/api/oauth/claude_cli/create_api_key"))?;
    let response = reqwest::blocking::Client::builder()
        // Never replay Bearer credentials at a redirected endpoint.
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(15))
        .build()?
        .post(endpoint)
        .header("Authorization", format!("Bearer {access_token}"))
        .send()
        .context("OAuth API-key creation request failed")?;
    if !response.status().is_success() {
        bail!(
            "Failed to create API key (HTTP {}): the server rejected the request. Your login may have expired; run 'codeness auth login' again, or check your network connection.",
            response.status().as_str()
        );
    }
    let content_length = response.content_length();
    let raw_body = credential_document::ZeroizingBytes::new(read_limited_body(
        response,
        content_length,
        MAX_OAUTH_RESPONSE_BYTES,
        "OAuth API-key endpoint",
    )?);
    let body = credential_document::ZeroizingJsonValue::new(
        serde_json::from_slice(&raw_body)
            .context("OAuth API-key endpoint returned invalid JSON")?,
    );
    body.get("raw_key")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .context(
            "Unable to create API key. The server accepted the request but did not return a key.",
        )
}

/// The account-info sweep shared by the refresh and both login paths.
/// The first-token-date fetch (`installOAuthTokens`, `auth.ts:95-98`) is
/// NOT made here: its endpoint consumer has no Rust counterpart — a named
/// blocker, not a silent skip.
fn attach_profile_and_roles(
    stored: &StoredOAuth,
    token_body: Option<&serde_json::Value>,
) -> Result<StoredOAuth> {
    let mut stored = stored.clone();
    let derived = if profile_already_complete(&stored) {
        None
    } else {
        fetch_profile_from_token(&stored.access_token)
            .as_ref()
            .and_then(profile_derived_from_raw)
    };
    match derived {
        Some(from_profile) => {
            stored.subscription_type = from_profile.subscription_type;
            stored.rate_limit_tier = from_profile.rate_limit_tier;
            if !account_already_stored(&stored, &from_profile.account) {
                stored.account = Some(from_profile.account);
            }
        }
        None if stored.account.is_none() => {
            stored.account = token_body.as_ref().and_then(|body| {
                token_account_envelope(
                    body.get("account")
                        .and_then(|account| account.get("uuid"))
                        .and_then(serde_json::Value::as_str),
                    body.get("account")
                        .and_then(|account| account.get("email_address"))
                        .and_then(serde_json::Value::as_str),
                    body.get("organization")
                        .and_then(|organization| organization.get("uuid"))
                        .and_then(serde_json::Value::as_str),
                )
            });
        }
        _ => {}
    }
    if stored.account.is_some()
        && let Ok(api_base) = configured_api_base_url()
    {
        let _ = fetch_and_store_user_roles_with_base(&mut stored, &api_base);
    }
    Ok(stored)
}

/// Pure builder for the token-account fallback envelope
/// (`installOAuthTokens`, `auth.ts:70-77`).
fn token_account_envelope(
    account_uuid: Option<&str>,
    email: Option<&str>,
    organization_uuid: Option<&str>,
) -> Option<OauthAccountInfo> {
    let account_uuid = account_uuid.filter(|value| !value.is_empty())?;
    let email_address = email.filter(|value| !value.is_empty())?;
    Some(OauthAccountInfo {
        account_uuid: account_uuid.to_owned(),
        email_address: email_address.to_owned(),
        organization_uuid: organization_uuid
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        ..OauthAccountInfo::default()
    })
}

/// `installOAuthTokens`' Console API-key step (`auth.ts:99-107`):
/// `createAndStoreApiKey` (`client.ts:311-342`) mints the key and
/// `saveApiKey` (`utils/auth.ts:1098-1164`) persists it. A failed mint OR a
/// failed persistence is a failed login — legacy lets both throw. The
/// macOS-keychain arm of `saveApiKey` is not ported; this build always takes
/// the config-store arm, which is legacy's own fallback when the keychain
/// write fails.
fn attach_created_api_key_with_base(
    stored: &StoredOAuth,
    api_base: &str,
    paths: &crate::config::SettingsPaths,
) -> Result<()> {
    let key = create_api_key_with_base(&stored.access_token, api_base)?;
    store_primary_api_key(&key, paths)
}

fn attach_created_api_key(stored: &mut StoredOAuth) -> Result<()> {
    let api_base = configured_api_base_url()?;
    let paths = crate::config::SettingsPaths::resolve()?;
    attach_created_api_key_with_base(stored, &api_base, &paths)
}

/// Legacy `populateOAuthAccountInfoIfNeeded`'s env-var leg
/// (`client.ts:466-481`): all three SDK-provided values must be present, and
/// the account is stored only while no account record exists yet.
fn account_info_from_env() -> Option<OauthAccountInfo> {
    let value = |name: &str| env::var(name).ok().filter(|value| !value.trim().is_empty());
    Some(OauthAccountInfo {
        account_uuid: value("CLAUDE_CODE_ACCOUNT_UUID")?,
        email_address: value("CLAUDE_CODE_USER_EMAIL")?,
        organization_uuid: Some(value("CLAUDE_CODE_ORGANIZATION_UUID")?),
        ..OauthAccountInfo::default()
    })
}

/// The pure half of the startup leg of `populateOAuthAccountInfoIfNeeded`
/// (`client.ts:462-526`). The env-var account is stored before the subscriber
/// gate (`:466-481`); then the profile fetch runs only for a Claude.ai
/// subscriber with `user:profile` and an incomplete record (`:488-498`).
fn populate_account_info_if_needed(stored: &StoredOAuth) -> Result<(StoredOAuth, bool)> {
    let mut stored = stored.clone();
    let mut changed = false;
    if stored.account.is_none()
        && let Some(account) = account_info_from_env()
    {
        stored.account = Some(account);
        changed = true;
    }
    let subscriber = should_use_claude_ai_auth(&stored.scopes);
    if !account_info_needs_populating(&stored, subscriber) {
        return Ok((stored, changed));
    }
    let Some(derived) = fetch_profile_from_token(&stored.access_token)
        .as_ref()
        .and_then(profile_derived_from_raw)
    else {
        return Ok((stored, changed));
    };
    stored.subscription_type = derived.subscription_type;
    stored.rate_limit_tier = derived.rate_limit_tier;
    if !account_already_stored(&stored, &derived.account) {
        stored.account = Some(derived.account);
    }
    Ok((stored, true))
}

/// [`populate_account_info_if_needed`] over the persisted `oauth.json` in
/// [`config_dir`], writing the record back only when something changed.
///
/// `src/entrypoints/init.ts:110` fires legacy's function without awaiting it
/// (`void populateOAuthAccountInfoIfNeeded()`). This port's profile fetch is
/// synchronous and bounded by its 10 s timeout, so the caller spawns it on a
/// thread; either way a network or write failure must never fail startup.
/// Returns whether the stored record changed. Never returns an error.
pub(crate) fn populate_account_info_at_startup() -> bool {
    let Ok(config_dir) = config_dir() else {
        return false;
    };
    let Ok(stored) = read_stored_oauth(&config_dir) else {
        return false;
    };
    match populate_account_info_if_needed(&stored) {
        Ok((updated, changed)) => {
            if changed {
                match persist_startup_enrichment_if_current(
                    &config_dir,
                    &stored,
                    &updated,
                    REFRESH_LOCK_WAIT,
                ) {
                    Ok(true) => return true,
                    Ok(false) => return false,
                    Err(error) => {
                        eprintln!("codeness: could not persist OAuth account info: {error:#}");
                        return false;
                    }
                }
            }
            changed
        }
        Err(error) => {
            eprintln!("codeness: could not populate OAuth account info: {error:#}");
            false
        }
    }
}

/// Parse the string a human pastes back from the manual (copy-paste) login page.
/// Legacy expects `authorizationCode#state` and rejects either half being
/// missing (`src/components/ConsoleOAuthFlow.tsx:315-324`), then resolves only
/// when the state matches the one it generated (`auth-code-listener.ts:164-169`,
/// which the manual path reaches via the same expected-state check). The `#`
/// separator and the state comparison are what stop a stolen or stale code from
/// being exchanged, so the Rust manual path enforces both rather than accepting
/// a bare code.
fn parse_manual_oauth_code(pasted: &str, expected_state: &str) -> Result<String> {
    let (code, state) = pasted.split_once('#').context(MANUAL_CODE_FORM_ERROR)?;
    validate_manual_code_parts(code, state, expected_state)?;
    Ok(code.to_owned())
}

/// Legacy `ConsoleOAuthFlow.tsx:317-327`'s "both halves present" check, kept as
/// the text the paste path already printed.
const MANUAL_CODE_FORM_ERROR: &str = "expected the authorization code in `code#state` form";

/// The state mismatch [`parse_manual_oauth_code`] rejects
/// (`src/services/oauth/auth-code-listener.ts:164-169`).
const MANUAL_CODE_STATE_ERROR: &str = "pasted authorization state did not match";

/// Validate the two halves the console dialog has already split
/// (`FlowCommand::SubmitManualCode { code, state }`) exactly as the single
/// `code#state` paste is validated, so the driver's exchange seam and the
/// stdin paste path cannot drift on what counts as a usable code.
fn validate_manual_code_parts(code: &str, state: &str, expected_state: &str) -> Result<()> {
    if code.is_empty() || state.is_empty() {
        bail!(MANUAL_CODE_FORM_ERROR);
    }
    // SECURITY: Use constant-time comparison for OAuth state validation
    // to prevent timing side-channel attacks.
    if !crate::security::constant_time_string_eq(state, expected_state) {
        bail!(MANUAL_CODE_STATE_ERROR);
    }
    Ok(())
}

/// The three ways the authorization-code flow can obtain a code, mirroring
/// legacy's split between the automatic and manual redirect
/// (`src/services/oauth/client.ts:75-80`, `src/services/oauth/index.ts:88-101`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodeCapture {
    /// Open a browser, capture the redirect on a loopback listener. Legacy's
    /// automatic flow; `redirect_uri` is `http://localhost:PORT/callback`.
    Automatic,
    /// Send the user to the copy-paste page and read `code#state` from the
    /// terminal. Legacy's manual flow; `redirect_uri` is `MANUAL_REDIRECT_URL`.
    ManualPaste,
    /// A code was supplied on the command line, so no browser opens and nothing
    /// is read from stdin. Legacy has no equivalent: this is the Rust CLI's
    /// headless seam, and it is what the loopback-fixture tests drive.
    Supplied,
}

/// Decide the capture mode from what the caller passed. Kept separate from the
/// flow so the precedence (explicit code, then an explicit `--manual`, then the
/// browser default) is testable without a socket.
fn code_capture_for(authorization_code: Option<&str>, manual_requested: bool) -> CodeCapture {
    if authorization_code.is_some() {
        CodeCapture::Supplied
    } else if manual_requested {
        CodeCapture::ManualPaste
    } else {
        CodeCapture::Automatic
    }
}

/// Build the authorize URL exactly as legacy's `buildAuthUrl` does
/// (`src/services/oauth/client.ts:46-105`): the `code=true` upsell marker, the
/// client id, `response_type=code`, the redirect the flow will actually listen
/// on, the scope set, and the S256 PKCE challenge plus CSRF state.
///
/// `login_hint`, `login_method` and `orgUUID` are legacy's account-preference
/// params (`:89-102`); the Rust CLI has no account picker yet, so they are never
/// appended, which is a UI gap rather than a wire difference.
fn build_authorize_url(
    authorize_base: &str,
    client_id: &str,
    redirect_uri: &str,
    scopes: &str,
    challenge: &str,
    state: &str,
) -> Result<String> {
    let mut url = reqwest::Url::parse(authorize_base).context("invalid OAuth authorize URL")?;
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", scopes)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    Ok(url.to_string())
}

// ---------------------------------------------------------------------------
// Manual authorization-code exchange (the Console OAuth dialog's paste field)
// ---------------------------------------------------------------------------
//
// Legacy's paste path is `ConsoleOAuthFlow.tsx:313-346` (split `code#state`,
// `oauthService.handleManualAuthCodeInput({authorizationCode, state})`) →
// `src/services/oauth/index.ts:157-167` (resolve the pending paste) →
// `client.exchangeCodeForTokens(code, state, codeVerifier, port, isManual,
// expiresIn)` (`src/services/oauth/client.ts:107-144`). The Rust console
// driver stops at `FlowCommand::SubmitManualCode { code, state }`, so the
// exchange is entered HERE, with the material the pending login already holds.

/// Legacy `exchangeCodeForTokens`'s JSON content type
/// (`src/services/oauth/client.ts:131`), carried as data so a test can assert
/// the header without a socket.
const OAUTH_JSON_CONTENT_TYPE: &str = "application/json";

/// Legacy's token-endpoint timeout, `timeout: 15000` ms
/// (`src/services/oauth/client.ts:132`).
const OAUTH_TOKEN_TIMEOUT_SECS: u64 = 15;

/// Token endpoints are small JSON documents. A bound here keeps a hostile or
/// broken endpoint from making the CLI allocate an unbounded response body
/// before it has any chance to reject the status or schema.
const MAX_OAUTH_RESPONSE_BYTES: usize = 64 * 1024;

/// OAuth credentials are opaque but never this large. Rejecting oversized
/// values prevents a malformed response from being persisted as a credential
/// or copied into an authorization header.
const MAX_OAUTH_TOKEN_BYTES: usize = 16 * 1024;
const MAX_OAUTH_SCOPES_BYTES: usize = 8 * 1024;
const MAX_OAUTH_EXPIRES_IN_SECS: u64 = 10 * 365 * 24 * 60 * 60;

/// A credential file is a single small object. The cap applies before parsing,
/// so a corrupt or replaced file cannot force a large allocation.
const MAX_UPSTREAM_OAUTH_BYTES: u64 = 256 * 1024;

/// One token-endpoint request as data: where it goes, the `Content-Type`
/// header, and the JSON body in legacy's key order.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenRequest {
    pub url: String,
    pub content_type: String,
    pub body: serde_json::Value,
}

impl std::fmt::Debug for TokenRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TokenRequest")
            .field("url", &self.url)
            .field("content_type", &self.content_type)
            .field("body", &"<redacted>")
            .finish()
    }
}

/// The part of a token-endpoint response legacy's exchange reads
/// (`src/services/oauth/client.ts:135-143`): the status code, its reason phrase
/// (axios's `statusText`, which the non-401 failure message interpolates) and
/// the parsed JSON body.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenEndpointReply {
    pub status: u16,
    pub status_text: String,
    pub body: serde_json::Value,
}

impl std::fmt::Debug for TokenEndpointReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TokenEndpointReply")
            .field("status", &self.status)
            .field("status_text", &self.status_text)
            .field("body", &"<redacted>")
            .finish()
    }
}

/// The single HTTP call the authorization-code exchange makes, behind a seam so
/// the paste path can be exercised with **no listener and no network**: the
/// production caller passes [`ReqwestTokenTransport`], the tests pass a
/// scripted one that records the request and replies from a fixture.
pub trait TokenTransport {
    fn post_json(&self, request: &TokenRequest) -> Result<TokenEndpointReply>;
}

/// The real transport: one blocking POST, legacy's 15 s timeout, a JSON body
/// and the JSON content type (`src/services/oauth/client.ts:130-133`).
///
/// The body is serialised with `serde_json::to_string` rather than left to
/// `RequestBuilder::json` so the bytes on the wire are the ones
/// [`TokenRequest`] shows: this crate enables `serde_json`'s `preserve_order`
/// feature (`Cargo.toml:40-42`), so the field order stays legacy's
/// `grant_type, code, redirect_uri, client_id, code_verifier, state` instead of
/// sorting.
pub struct ReqwestTokenTransport;

impl TokenTransport for ReqwestTokenTransport {
    fn post_json(&self, request: &TokenRequest) -> Result<TokenEndpointReply> {
        let response = reqwest::blocking::Client::builder()
            // Authorization codes and PKCE verifiers must not follow redirects.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(OAUTH_TOKEN_TIMEOUT_SECS))
            .build()?
            .post(&request.url)
            .header(reqwest::header::CONTENT_TYPE, &request.content_type)
            .body(serde_json::to_string(&request.body)?)
            .send()?;
        let status = response.status();
        let content_length = response.content_length();
        let body = read_limited_body(
            response,
            content_length,
            MAX_OAUTH_RESPONSE_BYTES,
            "OAuth token endpoint",
        )?;
        Ok(TokenEndpointReply {
            status: status.as_u16(),
            status_text: status.canonical_reason().unwrap_or_default().to_owned(),
            body: serde_json::from_slice(&body)
                .context("OAuth token endpoint returned invalid JSON")?,
        })
    }
}

/// The PKCE half of a login that is waiting for its authorization code: the
/// verifier and state legacy generates in `startOAuthFlow`
/// (`src/services/oauth/index.ts:54-56`), the `redirect_uri` the authorize URL
/// carried (`src/services/oauth/client.ts:75-80`; for the paste flow
/// [`MANUAL_REDIRECT_URL`], see [`resolve_manual_redirect_url`]), the client id,
/// and legacy's optional `expiresIn` (`:126-127`).
///
/// This is the data the console driver keeps between emitting the authorize
/// URL and receiving `FlowCommand::SubmitManualCode`: a login can be started and
/// completed without this module holding a thread or a socket open.
#[derive(Clone, PartialEq, Eq)]
pub struct PendingOAuthLogin {
    pub verifier: String,
    pub state: String,
    pub redirect_uri: String,
    pub client_id: String,
    pub expires_in_secs: Option<u64>,
}

impl std::fmt::Debug for PendingOAuthLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingOAuthLogin")
            .field("verifier", &redacted_presence(&self.verifier))
            .field("state", &redacted_presence(&self.state))
            .field("redirect_uri", &self.redirect_uri)
            .field("client_id", &self.client_id)
            .field("expires_in_secs", &self.expires_in_secs)
            .finish()
    }
}

impl PendingOAuthLogin {
    /// Legacy `generateCodeVerifier()` + `generateState()`
    /// (`src/services/oauth/crypto.ts`), at the sizes this module already
    /// generated: 32 random bytes for the verifier, 16 for the state, both
    /// base64url without padding.
    pub fn generate(redirect_uri: String, expires_in_secs: Option<u64>) -> Result<Self> {
        let mut verifier_bytes = [0u8; 32];
        getrandom::fill(&mut verifier_bytes).context("could not generate OAuth verifier")?;
        let mut state_bytes = [0u8; 16];
        getrandom::fill(&mut state_bytes).context("could not generate OAuth state")?;
        Ok(Self {
            verifier: URL_SAFE_NO_PAD.encode(verifier_bytes),
            state: URL_SAFE_NO_PAD.encode(state_bytes),
            redirect_uri,
            client_id: configured_client_id(),
            expires_in_secs,
        })
    }

    /// The S256 challenge the authorize URL carries
    /// (`build_authorize_url`, `src/services/oauth/crypto.ts`).
    pub fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()))
    }

    /// Legacy's token POST body for `code`, in legacy's key order
    /// (`src/services/oauth/client.ts:115-128`). `expires_in` is present only
    /// when the caller asked for one, appended after the six fixed fields
    /// exactly as legacy appends it — never a camelCase `expiresIn`.
    fn body_for(&self, code: &str) -> serde_json::Value {
        let mut body = serde_json::json!({
            "grant_type": "authorization_code",
            "code": code,
            "redirect_uri": self.redirect_uri,
            "client_id": self.client_id,
            "code_verifier": self.verifier,
            "state": self.state,
        });
        if let Some(seconds) = self.expires_in_secs {
            body["expires_in"] = serde_json::json!(seconds);
        }
        body
    }
}

/// Legacy `OAuthTokens`' exchange half (`src/services/oauth/types.ts:1-12`);
/// `formatTokens` (`src/services/oauth/index.ts:169-191`) adds the profile
/// fields, which the exchange itself never reads.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthCredential {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix seconds: legacy `expiresAt = Date.now() + expires_in * 1000`
    /// (`src/services/oauth/index.ts:178`), stored in seconds everywhere else
    /// in this module.
    pub expires_at: Option<u64>,
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for OAuthCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OAuthCredential")
            .field("access_token", &redacted_presence(&self.access_token))
            .field(
                "refresh_token",
                &self
                    .refresh_token
                    .as_deref()
                    .map_or("<absent>", redacted_presence),
            )
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl OAuthCredential {
    /// Write the credential through the same `oauth.json` path the login flows
    /// use, so a completed paste login takes effect like a browser one. The
    /// account bookkeeping (`attach_profile_and_roles`, the Console API-key
    /// mint) is NOT done here: it needs the profile round-trip
    /// [`manual_login_capture`] performs after its exchange, and doing it twice
    /// would be the only alternative.
    #[allow(dead_code)] // wired by the host once the driver's command is consumed
    pub fn persist(&self) -> Result<()> {
        persist_oauth(&StoredOAuth {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at: self.expires_at,
            scopes: self.scopes.clone(),
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        })
    }
}

/// What the paste exchange produced, as the console driver branches on it.
///
/// `Succeeded` is legacy's resolved token response; `Failed { message }` is the
/// exchange error's `(err as Error).message` — `ConsoleOAuthFlow.tsx:406-419`
/// renders exactly that (via `:364-384`'s `startOAuthFlow` handler, which may
/// substitute the retry sentence for a `Token exchange failed` message, or a TLS
/// hint) — so the dialog decides what to show from legacy's text rather than
/// from a re-worded one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualExchangeOutcome {
    Succeeded(OAuthCredential),
    Failed { message: String },
}

/// `Date.now() + expires_in` in Unix seconds, for a token response that may not
/// state a lifetime.
fn expires_at_from_seconds(seconds: Option<u64>) -> Option<u64> {
    seconds.and_then(|seconds| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|now| now.as_secs().saturating_add(seconds))
    })
}

/// Legacy's 401 text for a code exchange, verbatim
/// (`src/services/oauth/client.ts:136-138`).
const CODE_EXCHANGE_UNAUTHORIZED: &str = "Authentication failed: Invalid authorization code";

/// Interpret a token-endpoint reply exactly as `exchangeCodeForTokens` does
/// (`src/services/oauth/client.ts:135-143`): 401 → the invalid-code sentence,
/// any other non-200 → `Token exchange failed (status): statusText`, 200 → the
/// token response. A 200 without an `access_token` is a Rust-side guard
/// (legacy would carry `undefined` into the credential) and reports the same
/// text the loopback path uses.
///
/// These are the sentences legacy's own code builds, and they are what the
/// dialog's handler is written against: `ConsoleOAuthFlow.tsx:365-372` matches
/// `err.message.includes('Token exchange failed')` and replaces such an error
/// with `'Failed to exchange authorization code for access token. Please try
/// again.'`, passing every other message through. The driver needs the CLASS of
/// the failure, which is why the declared text is returned here rather than a
/// re-worded one.
///
/// Measured caveat, recorded rather than papered over: the legacy POST is
/// `axios.post` with no `validateStatus`, so axios REJECTS on any non-2xx before
/// `client.ts:135` runs. A shipped legacy CLI therefore shows axios's
/// `Request failed with status code 400` for a rejected code — text that does
/// NOT contain `Token exchange failed`, so that path renders `err.message`
/// verbatim instead of the retry sentence. Reproduced against this repository's
/// own axios with a loopback 400 fixture: `THREW_BEFORE_LEGACY_CHECK: true`,
/// `MESSAGE: Request failed with status code 400`, `RESPONSE_STATUS: 400`.
/// Keeping legacy's declared sentences here lets the Rust dialog implement the
/// same substring branch; a host wanting byte-identical text to today's legacy
/// binary must render axios's sentence for a non-2xx instead.
fn code_exchange_outcome(reply: &TokenEndpointReply) -> ManualExchangeOutcome {
    if reply.status == 401 {
        return ManualExchangeOutcome::Failed {
            message: CODE_EXCHANGE_UNAUTHORIZED.to_owned(),
        };
    }
    if reply.status != 200 {
        return ManualExchangeOutcome::Failed {
            message: format!(
                "Token exchange failed ({}): {}",
                reply.status, reply.status_text
            ),
        };
    }
    let access_token = match reply
        .body
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .map(|value| validate_oauth_token_value(value, "access_token"))
    {
        Some(Ok(value)) => value,
        Some(Err(error)) => {
            return ManualExchangeOutcome::Failed {
                message: format!("{error:#}"),
            };
        }
        None => {
            return ManualExchangeOutcome::Failed {
                message: "OAuth response is missing access_token".to_owned(),
            };
        }
    };
    let expires_at = match expires_at_from_body(&reply.body) {
        Ok(expires_at) => expires_at,
        Err(error) => {
            return ManualExchangeOutcome::Failed {
                message: format!("{error:#}"),
            };
        }
    };
    let refresh_token = match reply.body.get("refresh_token") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(value)) if value.trim().is_empty() => None,
        Some(serde_json::Value::String(value)) => {
            match validate_oauth_token_value(value, "refresh_token") {
                Ok(value) => Some(value.to_owned()),
                Err(error) => {
                    return ManualExchangeOutcome::Failed {
                        message: format!("{error:#}"),
                    };
                }
            }
        }
        Some(_) => {
            return ManualExchangeOutcome::Failed {
                message: "OAuth response has a non-string refresh_token".to_owned(),
            };
        }
    };
    let scopes = match parse_oauth_scopes(reply.body.get("scope"), "") {
        Ok(scopes) => scopes,
        Err(error) => {
            return ManualExchangeOutcome::Failed {
                message: format!("{error:#}"),
            };
        }
    };
    ManualExchangeOutcome::Succeeded(OAuthCredential {
        access_token: access_token.to_owned(),
        refresh_token,
        expires_at,
        scopes,
    })
}

/// Complete the paste flow the console driver hands over as
/// `FlowCommand::SubmitManualCode { code, state }`: validate the pasted halves,
/// resolve the token URL this module resolves for every login
/// ([`configured_token_url`] + [`validate_oauth_endpoint`]), and perform the same
/// exchange the loopback callback path performs — same body
/// ([`PendingOAuthLogin::body_for`]), same transport call, same 15 s timeout.
///
/// The one deliberate difference from legacy's paste path: the pasted `state` is
/// compared here, before anything is sent. Legacy posts it and lets the server
/// compare (`src/services/oauth/client.ts:123`); this port already enforces the
/// comparison for the terminal paste ([`parse_manual_oauth_code`]), and a
/// check that never touches the network cannot be weaker than one that does.
///
/// Returns [`ManualExchangeOutcome`] rather than `Result` because both halves
/// are ordinary outcomes for the driver: it renders `Failed { message }` on its
/// error screen and persists `Succeeded`'s credential. Nothing here opens a
/// browser, reads stdin, prints, or writes; the only I/O is whatever `transport`
/// does.
#[allow(dead_code)] // no production caller yet: the dialog's host wiring is separate
pub fn submit_manual_authorization_code(
    code: &str,
    state: &str,
    pending: &PendingOAuthLogin,
    transport: &dyn TokenTransport,
) -> ManualExchangeOutcome {
    if let Err(error) = validate_manual_code_parts(code, state, &pending.state) {
        return ManualExchangeOutcome::Failed {
            message: format!("{error:#}"),
        };
    }
    // The same two calls every login leg makes, in the same order: the
    // `CLAUDE_CODE_CUSTOM_OAUTH_URL` gate is a property of the config read
    // (`configured_token_url`), so an unapproved base fails here even though
    // this leg's destination is a pin.
    let token_url = match configured_token_url() {
        Ok(url) => url,
        Err(error) => {
            return ManualExchangeOutcome::Failed {
                message: format!("{error:#}"),
            };
        }
    };
    if let Err(error) = validate_oauth_endpoint(&token_url) {
        return ManualExchangeOutcome::Failed {
            message: format!("{error:#}"),
        };
    }
    let reply = match transport.post_json(&TokenRequest {
        url: token_url,
        content_type: OAUTH_JSON_CONTENT_TYPE.to_owned(),
        body: pending.body_for(code),
    }) {
        Ok(reply) => reply,
        // A transport error stands in for axios's rejection: legacy surfaces the
        // network error's own message, so its text is kept behind a fixed
        // prefix rather than replaced with a generic sentence.
        Err(error) => {
            return ManualExchangeOutcome::Failed {
                message: format!("OAuth token request failed: {error:#}"),
            };
        }
    };
    code_exchange_outcome(&reply)
}

fn manual_login_with_mode(authorization_code: Option<String>, setup_token: bool) -> Result<()> {
    manual_login_capture(authorization_code, setup_token, false)
}

/// The `/login` dialog entry point (`src/commands/login/login.tsx` →
/// `ConsoleOAuthFlow.tsx:startOAuth`): the browser PKCE + loopback flow.
/// Shares [`manual_login_capture`] verbatim so the PKCE verifier, authorize
/// URL, loopback listener, token POST and `persist_oauth` are one code path
/// with `codeness auth login`. The dialog's surrounding state machine
/// (`tty::console_oauth_flow`) drives the menus; this only runs the exchange.
/// `manual_requested` selects the paste capture (`CodeCapture::ManualPaste`)
/// when the dialog offers it.
pub fn interactive_login(manual_requested: bool) -> Result<()> {
    manual_login_capture(None, false, manual_requested)
}

fn manual_login_capture(
    authorization_code: Option<String>,
    setup_token: bool,
    manual_requested: bool,
) -> Result<()> {
    // Legacy's `getOauthConfig()` gate runs before any destination is chosen, so
    // an unapproved `CLAUDE_CODE_CUSTOM_OAUTH_URL` fails here even when the
    // operator also pinned `CLAUDE_CODE_OAUTH_AUTHORIZE_URL` — the throw is a
    // property of the config read, not of the field that would have used it.
    let custom_base = custom_oauth_base()?;
    let authorize_url = resolve_authorize_url(custom_base.as_deref())?;

    let capture = code_capture_for(authorization_code.as_deref(), manual_requested);
    // A pinned `CLAUDE_CODE_OAUTH_REDIRECT_URI` replaces the loopback listener;
    // that is what lets a test (or a jump-host operator) drive the exchange
    // against a fixture instead of a browser.
    let override_redirect = env::var("CLAUDE_CODE_OAUTH_REDIRECT_URI")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let loopback = match capture {
        CodeCapture::Automatic if override_redirect.is_none() => Some(
            std::net::TcpListener::bind(("localhost", 0))
                .context("could not start OAuth callback listener")?,
        ),
        _ => None,
    };
    // Legacy's automatic `redirect_uri` is `http://localhost:${port}/callback`
    // (`src/services/oauth/client.ts:79`) — the host string `localhost`, not
    // `127.0.0.1`, because the loopback redirect is registered that way and an
    // exact-match failure is the server's `invalid_grant`. The listener binds
    // `("localhost", 0)` so binding and the URI name stay consistent.
    let redirect_uri = match (&loopback, &override_redirect) {
        (Some(listener), None) => {
            let port = listener.local_addr()?.port();
            format!("http://localhost:{port}/callback")
        }
        (_, Some(uri)) => uri.clone(),
        // The paste-flow redirect; see `resolve_manual_redirect_url` for why an
        // approved custom base has to rewrite it.
        (None, None) => resolve_manual_redirect_url(custom_base.as_deref()),
    };
    // The PKCE bundle: [`PendingOAuthLogin::generate`] is legacy's
    // `generateCodeVerifier()`/`generateState()` pair, and the same bundle is
    // what the console driver keeps between printing this URL and the pasted
    // code arriving — so both capture modes exchange through one description of
    // the pending login.
    let pending = PendingOAuthLogin::generate(
        redirect_uri.clone(),
        setup_token.then_some(SETUP_TOKEN_EXPIRES_IN_SECS),
    )?;
    // `setup-token` narrows the authorize scope to the single inference scope;
    // a normal login requests the full union (`client.ts:81-84`).
    let scopes = configured_scopes(setup_token);
    let url = build_authorize_url(
        &authorize_url,
        &pending.client_id,
        &redirect_uri,
        &scopes,
        &pending.challenge(),
        &pending.state,
    )?;
    println!("Open this URL in a browser to authorize CodeNess:\n{url}");

    let code = match (authorization_code, loopback.as_ref()) {
        // A code on the command line is used verbatim: no browser opens, no
        // paste is requested. This is the headless seam the tests and CI use.
        (Some(code), _) => code,
        // Automatic capture: open the browser and read the loopback callback.
        // This is the path legacy's `/login` dialog takes.
        (None, Some(listener)) => {
            if !open_browser(&url) {
                println!("Could not open a browser automatically; use the URL above.");
            }
            receive_oauth_callback(listener, &pending.state)?
        }
        // Manual paste with no code: gated on an interactive stdin so a
        // piped/CI invocation fails fast rather than hanging on a read that
        // never returns.
        (None, None) => {
            if !std::io::stdin().is_terminal() {
                bail!(
                    "the paste-a-code OAuth flow needs an interactive terminal; run `codeness \
                     auth login` for the browser flow, or pass `--authorization-code CODE`"
                );
            }
            eprint!("Paste the authorization code (format: code#state): ");
            let mut pasted = String::new();
            std::io::stdin().read_line(&mut pasted)?;
            parse_manual_oauth_code(pasted.trim(), &pending.state)?
        }
    };
    if code.is_empty() {
        bail!("authorization code cannot be empty");
    }
    let token_url = configured_token_url()?;
    let token_url = validate_oauth_endpoint(&token_url)?;
    // The same transport call the pasted-code seam
    // ([`submit_manual_authorization_code`]) makes, against the same body
    // builder: legacy's `setup-token` asks for the long-lived token by adding
    // the snake_case `expires_in` to the token POST (`client.ts:126-127`), and
    // [`PendingOAuthLogin`] carries that request instead of a camelCase key.
    let reply = ReqwestTokenTransport
        .post_json(&TokenRequest {
            url: token_url.to_string(),
            content_type: OAUTH_JSON_CONTENT_TYPE.to_owned(),
            body: pending.body_for(&code),
        })
        .context("OAuth authorization-code exchange failed")?;
    // `{status} {StatusText}`, the shape `reqwest::StatusCode`'s `Display` gave
    // this message before the transport seam existed.
    let status = format!("{} {}", reply.status, reply.status_text);
    let body = reply.body;
    if !(200..300).contains(&reply.status) {
        let message = oauth_endpoint_error_message(&body, "authorization-code exchange failed");
        bail!("OAuth authorization-code exchange failed ({status}): {message}");
    }
    let stored = stored_oauth_from_token_response(&body, None, &scopes)?;
    let access_token = stored.access_token.clone();
    if setup_token {
        println!("Setup token generated. Set it in your shell as:");
        println!("CLAUDE_CODE_OAUTH_TOKEN={access_token}");
    } else {
        let mut stored = attach_profile_and_roles(&stored, Some(&body))?;
        if !should_use_claude_ai_auth(&stored.scopes) {
            attach_created_api_key(&mut stored)?;
        }
        persist_oauth(&stored)?;
        println!("Login successful.");
    }
    Ok(())
}

/// The program and arguments used to open a URL, returned as DATA so the
/// Windows shell-splitting bug this replaces is testable without launching a
/// browser or reaching a network.
///
/// The old Windows arm built `cmd /C start "" <url>`. `cmd` re-parses the
/// reassembled command line itself, so a URL containing `&` — which every real
/// authorize URL does — was split into separate commands at each `&`: only the
/// text before the first one reached `start`, and each later parameter was
/// executed as a command name. Proved directly, no browser involved:
/// `Command::new("cmd").args(["/C","echo",
/// "http://127.0.0.1:1/x?client_id=A&response_type=B"])` printed
/// `http://127.0.0.1:1/x?client_id=A` on stdout and
/// `'response_type' is not recognized as an internal or external command` on
/// stderr with a failing status. So `setup-token` never opened the authorize
/// page and then blocked waiting for a callback that could not arrive.
///
/// `rundll32 url,OpenURL <url>` is what legacy uses for exactly this reason
/// (`src/utils/browser.ts:49-56`, `execFileNoThrow('rundll32',
/// ['url,OpenURL', url])`): no shell is involved, so the URL passes to the
/// handler as a single literal argument. This Windows-only port has no other
/// opener; the legacy mac/Linux arms are not ported.
fn browser_command(url: &str) -> (&'static str, Vec<String>) {
    ("rundll32", vec!["url,OpenURL".to_owned(), url.to_owned()])
}

fn open_browser(url: &str) -> bool {
    let (program, args) = browser_command(url);
    let mut command = std::process::Command::new(program);
    command.args(&args);
    command.status().is_ok_and(|status| status.success())
}

fn receive_oauth_callback(
    listener: &std::net::TcpListener,
    expected_state: &str,
) -> Result<String> {
    println!("Waiting for the OAuth callback on localhost...");
    let (mut stream, _) = listener
        .accept()
        .context("OAuth callback listener failed")?;
    let mut bytes = [0u8; 8192];
    let size = std::io::Read::read(&mut stream, &mut bytes)?;
    let request = String::from_utf8_lossy(&bytes[..size]);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("GET "))
        .and_then(|line| line.split_whitespace().next())
        .context("OAuth callback request was malformed")?;
    let callback = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))?;
    let code = callback
        .query_pairs()
        .find(|(name, _)| name == "code")
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            callback
                .query_pairs()
                .find(|(name, _)| name == "error_description")
                .map(|(_, value)| value.into_owned())
                .filter(|value| !value.is_empty())
        })
        .context("OAuth callback did not contain an authorization code")?;
    if callback
        .query_pairs()
        .find(|(name, _)| name == "error_description")
        .is_some()
    {
        bail!("OAuth authorization failed: {code}");
    }
    let state = callback
        .query_pairs()
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.into_owned())
        .context("OAuth callback is missing state")?;
    // SECURITY: Use constant-time comparison to prevent timing side-channel attacks
    // that could allow state forgery. Standard == operator returns early on first
    // mismatch, leaking information through timing analysis.
    if !crate::security::constant_time_string_eq(&state, expected_state) {
        bail!("OAuth callback state did not match");
    }
    let body = "Authorization received. You can close this window.";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
    Ok(code)
}

/// Write `oauth.json` through the protected credential writer.
///
/// New files carry a DPAPI-encrypted payload rather than plaintext JSON. A
/// legacy plaintext file is still readable by [`read_private_credential_file`]
/// and is replaced with the protected form on the next write. After the atomic
/// persist, [`tighten_windows_acl`] drops inheritance and grants full control
/// only to the current user, SYSTEM and Administrators. If `icacls` is
/// unavailable or fails, the returned warning names the reduced ACL protection
/// instead of claiming a restriction that was not applied. Only the file's DACL
/// is tightened; the parent directory keeps the inherited ACL, so every write
/// re-applies this step.
fn write_oauth_credentials(path: &Path, contents: &[u8]) -> Result<Option<&'static str>> {
    // SettingsResolver applies this limit to the on-disk file before decoding
    // its DPAPI envelope. Check both the JSON payload and the encoded envelope
    // before creating a temporary file, so an oversized profile cannot replace
    // credentials the resolver can still read.
    let protected = credential_document::encode_bounded_credential_document(
        contents,
        crate::config::MAX_OAUTH_FILE_BYTES,
    )?;
    write_atomic_private_credential_file(path, &protected)
}

#[path = "credential_document.rs"]
mod credential_document;
pub(crate) use credential_document::ZeroizingBytes;
use credential_document::encode_credential_document;

/// Redact the legacy plaintext managed key before creating config backups.
pub(crate) fn redact_config_backup(bytes: &[u8]) -> Result<Vec<u8>> {
    credential_document::redact_config_backup(bytes)
}

pub(crate) fn protect_global_config(config: &serde_json::Value) -> Result<serde_json::Value> {
    credential_document::protect_global_config(config)
}

/// Rewrite only this document's regular backup files; do not delete unrelated
/// backups or hide a malformed/read-only file that needs manual cleanup.
fn sanitize_managed_key_backups(paths: &crate::config::SettingsPaths) -> Result<()> {
    sanitize_managed_key_backups_with_limit(paths, crate::config::MAX_PUBLIC_CONFIG_BYTES)
}

fn sanitize_managed_key_backups_with_limit(
    paths: &crate::config::SettingsPaths,
    max_bytes: u64,
) -> Result<()> {
    let file = paths.legacy_global_config_file();
    let name = file
        .file_name()
        .context("global config has no file name")?
        .to_string_lossy();
    let backup_dir = paths.backup_dir();
    let mut candidates = Vec::new();
    if backup_dir.is_dir() {
        for entry in fs::read_dir(&backup_dir)? {
            let entry = entry?;
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            if entry_name.starts_with(&format!("{name}.backup."))
                || entry_name.starts_with(&format!("{name}.corrupted."))
            {
                candidates.push(entry.path());
            }
        }
    }
    if let Some(parent) = file.parent() {
        if parent != backup_dir {
            for entry in fs::read_dir(parent)? {
                let entry = entry?;
                let entry_name = entry.file_name().to_string_lossy().into_owned();
                if entry_name == format!("{name}.backup")
                    || entry_name.starts_with(&format!("{name}.backup."))
                {
                    candidates.push(entry.path());
                }
            }
        }
    }
    for path in candidates {
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            bail!(
                "refusing to rewrite non-regular config backup {}",
                path.display()
            );
        }
        // Open once, re-check the opened target, then apply the same 64 MiB
        // public-config bound used by active configuration readers.
        let backup = fs::File::open(&path)?;
        let opened_metadata = backup.metadata()?;
        if !opened_metadata.is_file() {
            bail!(
                "refusing to rewrite non-regular config backup {}",
                path.display()
            );
        }
        let bytes = read_bounded_credential_bytes(backup, max_bytes)
            .with_context(|| format!("could not read config backup {}", path.display()))?;
        let redacted = redact_config_backup(&bytes)
            .with_context(|| format!("could not sanitize config backup {}", path.display()))?;
        if redacted.as_slice() != &*bytes {
            crate::config::write_text_atomically(&path, &redacted)?;
        }
    }
    Ok(())
}

fn warn_unsanitized_managed_key_backups(paths: &crate::config::SettingsPaths) {
    if let Err(error) = sanitize_managed_key_backups(paths) {
        eprintln!(
            "Warning: a historical config backup could not be sanitized ({error:#}); it may still contain a plaintext API key. Review those backups manually."
        );
    }
}

pub(crate) fn read_private_credential_file_zeroizing(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> Result<ZeroizingBytes> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not read {what} {}; {recovery}", path.display()))?;
    if metadata.len() > max_bytes {
        bail!(
            "{what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    // Metadata is an early rejection only. A file can grow or be replaced
    // between the metadata check and open, so enforce the limit on the open
    // handle itself and never read more than one byte past the limit.
    let file = fs::File::open(path)
        .with_context(|| format!("could not read {what} {}; {recovery}", path.display()))?;
    let bytes = read_bounded_credential_bytes(file, max_bytes)
        .with_context(|| format!("could not read {what} {}; {recovery}", path.display()))?;
    credential_document::decode_credential_document(&bytes, path, max_bytes, what, recovery)
}

fn read_bounded_credential_bytes(reader: impl Read, max_bytes: u64) -> Result<ZeroizingBytes> {
    let read_limit = max_bytes
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("credential file size limit is too large"))?;
    let read_limit = usize::try_from(read_limit)
        .map_err(|_| anyhow::anyhow!("credential file size limit is too large"))?;

    let mut buffer = Vec::new();
    let read_result = reader.take(read_limit as u64).read_to_end(&mut buffer);
    // Wrap the partial buffer before propagating any I/O error, so bytes read
    // before a failure are wiped on the error path too.
    let bytes = credential_document::ZeroizingBytes::new(buffer);
    read_result.context("could not read bounded credential bytes")?;
    if bytes.len() as u64 > max_bytes {
        bail!("credential file exceeded the {max_bytes}-byte limit");
    }
    Ok(bytes)
}

/// Read a credential file with a hard size bound. A protected envelope is
/// decrypted with current-user DPAPI; a legacy plaintext JSON document is
/// returned as-is so existing installs keep working. An envelope that is
/// present but malformed, unsupported, or undecryptable is an error rather than
/// a plaintext fallback. Every direct reader of these files must call this
/// helper; reading the envelope as JSON yields no credential fields.
pub(crate) fn read_private_credential_file(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> Result<Vec<u8>> {
    Ok(
        read_private_credential_file_zeroizing(path, max_bytes, what, recovery)?
            .into_vec_unprotected(),
    )
}

/// Shared private-file writer for credentials owned by this CLI. The plaintext
/// is encrypted with current-user DPAPI, wrapped in a small JSON envelope, and
/// written to an exclusively-created sibling. The DACL is tightened before the
/// encrypted bytes are written when possible, and the replacement is atomic.
pub(crate) fn write_private_credential_file(
    path: &Path,
    contents: &[u8],
) -> Result<Option<&'static str>> {
    let protected = encode_credential_document(contents)?;
    write_atomic_private_credential_file(path, &protected)
}

/// Match a bounded credential reader: reject oversize plaintext or envelopes
/// before starting the atomic write.
pub(crate) fn write_bounded_private_credential_file(
    path: &Path,
    contents: &[u8],
    max_bytes: u64,
) -> Result<Option<&'static str>> {
    let protected = credential_document::encode_bounded_credential_document(contents, max_bytes)?;
    write_atomic_private_credential_file(path, &protected)
}

/// Merge an owned private JSON store, preserving decoded existing fields.
/// This is deliberately not `update_global_config`: credentials must never enter
/// global-config backups or be parsed as an opaque DPAPI envelope by a caller.
pub(crate) fn update_private_credential_document<T>(
    path: &Path,
    update: impl FnOnce(&mut serde_json::Value) -> Result<T>,
) -> Result<T> {
    const MAX_DOCUMENT_BYTES: u64 = 1024 * 1024;
    crate::config::with_document_lock(path, || {
        let mut document = credential_document::ZeroizingJsonValue::new(match fs::metadata(path) {
            Ok(_) => {
                let bytes = read_private_credential_file_zeroizing(
                    path,
                    MAX_DOCUMENT_BYTES,
                    "provider credentials",
                    "restore the private store before changing providers",
                )?;
                credential_document::private_object(&bytes)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(error) => return Err(error).context("could not read private credential store"),
        });
        let before = credential_document::ZeroizingJsonValue::new(document.clone());
        let result = update(&mut document)?;
        if *document != *before {
            let contents =
                credential_document::ZeroizingBytes::new(serde_json::to_vec(&*document)?);
            let protected = credential_document::encode_bounded_credential_document(
                &contents,
                MAX_DOCUMENT_BYTES,
            )?;
            if let Some(warning) = write_atomic_private_credential_file(path, &protected)? {
                eprintln!("{warning}");
            }
        }
        Ok(result)
    })
}

fn write_atomic_private_credential_file(
    path: &Path,
    contents: &[u8],
) -> Result<Option<&'static str>> {
    let parent = path
        .parent()
        .context("credential file has no parent directory")?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "refusing to replace credential file through symlink {}",
            path.display()
        );
    }
    // A `NamedTempFile` is created exclusively in the destination directory, so
    // the token is never reachable under a predictable name, and it is removed
    // on any early return — unlike the previous fixed `oauth.json.tmp`, which
    // left a plaintext token behind if the rename failed.
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    // Carry over the existing file's readonly flag if one is set; on Windows
    // that is the only thing `Permissions` can express, and it is not an
    // access control — hence the warning below rather than a claim here.
    if let Ok(metadata) = fs::metadata(path) {
        let _ = temporary.as_file().set_permissions(metadata.permissions());
    }
    // Tighten before writing the secret. If this fails, the final ACL attempt
    // after the rename still runs; the warning is based on that final result.
    let _ = tighten_windows_acl(temporary.path());
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    // `persist` replaces the destination rather than failing on it. On Windows
    // `fs::rename` refuses an existing target, which the old remove-then-rename
    // worked around by briefly *deleting* the live credential: a crash in that
    // window logged the user out.
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not replace credential file {}", path.display()))?;
    let post_tightened = tighten_windows_acl(path);
    if post_tightened {
        Ok(None)
    } else {
        Ok(Some(
            "Warning: credential file is DPAPI-encrypted, but the Windows ACL \
             tightening (icacls) did not run; other processes running as this \
             user may be able to read and decrypt it.",
        ))
    }
}

/// Drop inherited ACEs on the credential file and grant full control only to
/// the current user, SYSTEM and Administrators. Best-effort: returns `false`
/// when `icacls` is missing, the username is unknown, or the command fails —
/// the caller then keeps the plaintext warning rather than claiming a
/// restriction that was not applied.
pub(crate) fn tighten_windows_acl(path: &Path) -> bool {
    let Some(user) = std::env::var_os("USERNAME").filter(|value| !value.is_empty()) else {
        return false;
    };
    let grant = format!("{}:F", user.to_string_lossy());
    let output = std::process::Command::new("icacls")
        .arg(path)
        .args([
            "/inheritance:r",
            "/grant:r",
            &grant,
            "/grant:r",
            "SYSTEM:F",
            "/grant:r",
            "BUILTIN\\Administrators:F",
        ])
        .output();
    matches!(output, Ok(output) if output.status.success())
}

fn persist_account_info(config_dir: &Path, stored: &StoredOAuth) -> Result<()> {
    let path = config_dir.join("oauth.json");
    let serialized = credential_document::ZeroizingString::new(crate::json::to_string_js(stored)?);
    if let Some(warning) = write_oauth_credentials(&path, serialized.as_bytes())? {
        eprintln!("{warning}");
    }
    Ok(())
}

fn persist_oauth(stored: &StoredOAuth) -> Result<()> {
    let config_dir = config_dir()?;
    persist_oauth_login_at(&config_dir, stored, REFRESH_LOCK_WAIT)
}

/// Persist a successful login and clear the upstream logout tombstone under
/// the same locks as logout and refresh. This makes the credential write and
/// the marker transition one ordered operation for both in-process and
/// cross-process callers.
fn persist_oauth_login_at(
    config_dir: &Path,
    stored: &StoredOAuth,
    lock_wait: std::time::Duration,
) -> Result<()> {
    let flight = oauth_refresh_flight_lock(config_dir);
    let _flight_guard = flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _process_lock = acquire_refresh_file_lock(config_dir, lock_wait).ok_or_else(|| {
        anyhow::anyhow!(
            "could not coordinate OAuth login with an in-flight refresh or logout; credentials were left unchanged"
        )
    })?;
    persist_account_info(config_dir, stored)?;
    // Any successful login/authenticate path writes through here, so it is the
    // one place that must lift the logout tombstone.
    clear_upstream_oauth_logged_out(config_dir)
}

#[cfg(test)]
#[path = "../tests/historical_credential_backup_regressions.rs"]
mod historical_credential_backup_regressions;

#[cfg(test)]
#[path = "../tests/protected_custom_credential_read_regressions.rs"]
mod protected_custom_credential_read_regressions;

#[cfg(test)]
mod oauth_persistence_size_tests {
    use super::*;
    use std::io::{self, Cursor};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountingReader {
        cursor: Cursor<Vec<u8>>,
        bytes_read: Arc<AtomicUsize>,
        fail_after: Option<usize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let position = self.cursor.position() as usize;
            if self.fail_after.is_some_and(|limit| position >= limit) {
                return Err(io::Error::other("synthetic reader failure"));
            }
            let available = self.fail_after.map_or(buffer.len(), |limit| {
                limit.saturating_sub(position).min(buffer.len())
            });
            let read = self.cursor.read(&mut buffer[..available])?;
            self.bytes_read.fetch_add(read, Ordering::SeqCst);
            Ok(read)
        }
    }

    fn counting_reader(
        data: &[u8],
        fail_after: Option<usize>,
    ) -> (CountingReader, Arc<AtomicUsize>) {
        let bytes_read = Arc::new(AtomicUsize::new(0));
        (
            CountingReader {
                cursor: Cursor::new(data.to_vec()),
                bytes_read: Arc::clone(&bytes_read),
                fail_after,
            },
            bytes_read,
        )
    }

    fn native_oauth_document_with_size(size: usize) -> Vec<u8> {
        const PREFIX: &[u8] = br#"{"access_token":"synthetic-token","padding":""#;
        const SUFFIX: &[u8] = b"\"}";
        assert!(size >= PREFIX.len() + SUFFIX.len());
        let mut contents = Vec::with_capacity(size);
        contents.extend_from_slice(PREFIX);
        contents.resize(size - SUFFIX.len(), b'x');
        contents.extend_from_slice(SUFFIX);
        contents
    }

    fn synthetic_oauth(display_name: String) -> StoredOAuth {
        StoredOAuth {
            access_token: "synthetic-access-token".to_owned(),
            refresh_token: Some("synthetic-refresh-token".to_owned()),
            expires_at: Some(1_900_000_000),
            scopes: vec!["user:profile".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: Some(OauthAccountInfo {
                account_uuid: "synthetic-account".to_owned(),
                email_address: "synthetic@example.invalid".to_owned(),
                display_name: Some(display_name),
                ..OauthAccountInfo::default()
            }),
        }
    }

    fn serialized(record: &StoredOAuth) -> Vec<u8> {
        crate::json::to_string_js(record)
            .expect("serialize synthetic OAuth record")
            .into_bytes()
    }

    #[test]
    fn native_oauth_reader_accepts_a_document_at_the_file_size_limit() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        fs::write(
            directory.path().join("oauth.json"),
            native_oauth_document_with_size(crate::config::MAX_OAUTH_FILE_BYTES as usize),
        )
        .expect("write synthetic OAuth document");

        assert!(read_stored_oauth(directory.path()).is_ok());
    }

    #[test]
    fn native_oauth_reader_rejects_a_document_one_byte_over_the_file_size_limit() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        fs::write(
            directory.path().join("oauth.json"),
            native_oauth_document_with_size(crate::config::MAX_OAUTH_FILE_BYTES as usize + 1),
        )
        .expect("write synthetic OAuth document");

        assert!(read_stored_oauth(directory.path()).is_err());
    }

    #[test]
    fn bounded_credential_reader_accepts_exact_limit_and_rejects_one_extra_byte() {
        let exact = read_bounded_credential_bytes(Cursor::new(b"abcd".to_vec()), 4)
            .expect("accept exact-limit credential input");
        assert_eq!(exact.as_ref(), b"abcd");

        let (reader, bytes_read) = counting_reader(b"abcde-further-data", None);
        assert!(read_bounded_credential_bytes(reader, 4).is_err());
        assert_eq!(bytes_read.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn bounded_credential_reader_zeroizes_partial_bytes_after_read_error() {
        credential_document::reset_thread_zeroized_bytes();
        let (reader, bytes_read) = counting_reader(b"partial-secret", Some(4));

        assert!(read_bounded_credential_bytes(reader, 32).is_err());
        assert_eq!(bytes_read.load(Ordering::SeqCst), 4);
        assert!(credential_document::thread_zeroized_bytes() >= 4);
    }

    #[cfg(windows)]
    #[test]
    fn oauth_below_resolver_file_limit_round_trips_from_temp_path() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let path = directory.path().join("oauth.json");
        let record = synthetic_oauth("x".repeat(40 * 1024));

        write_oauth_credentials(&path, &serialized(&record))
            .expect("write bounded synthetic OAuth record");

        assert!(
            fs::metadata(&path).expect("OAuth file metadata").len()
                <= crate::config::MAX_OAUTH_FILE_BYTES
        );
        let contents = read_private_credential_file(
            &path,
            crate::config::MAX_OAUTH_FILE_BYTES,
            "OAuth credentials",
            "test recovery",
        )
        .expect("read through the resolver's file-size limit");
        let decoded: StoredOAuth =
            serde_json::from_slice(&contents).expect("parse round-tripped OAuth record");
        assert_eq!(decoded.access_token, record.access_token);
        assert_eq!(decoded.refresh_token, record.refresh_token);
        assert_eq!(
            decoded
                .account
                .as_ref()
                .and_then(|account| account.display_name.as_deref()),
            record
                .account
                .as_ref()
                .and_then(|account| account.display_name.as_deref())
        );
    }

    #[cfg(windows)]
    #[test]
    fn oauth_envelope_expansion_counts_against_resolver_file_limit() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let path = directory.path().join("oauth.json");
        let record = synthetic_oauth("x".repeat(50 * 1024));
        let contents = serialized(&record);
        assert!(contents.len() as u64 <= crate::config::MAX_OAUTH_FILE_BYTES);

        assert!(write_oauth_credentials(&path, &contents).is_err());
        assert!(!path.exists(), "oversized envelope must not be written");
    }

    #[test]
    fn oversized_oauth_write_does_not_replace_existing_credentials() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let path = directory.path().join("oauth.json");
        let existing_bytes = b"synthetic existing credential bytes";
        fs::write(&path, existing_bytes).expect("seed synthetic existing bytes");
        let oversized = synthetic_oauth("x".repeat(80 * 1024));
        let oversized_contents = serialized(&oversized);
        assert!(oversized_contents.len() as u64 > crate::config::MAX_OAUTH_FILE_BYTES);

        assert!(write_oauth_credentials(&path, &oversized_contents).is_err());

        let after = fs::read(&path).expect("read preserved bytes");
        assert_eq!(
            after.as_slice(),
            existing_bytes.as_slice(),
            "an oversized synthetic payload must not replace prior bytes"
        );
    }
}

#[cfg(all(test, windows))]
mod provider_credential_persistence_size_tests {
    use super::fs;
    use serde_json::json;

    #[test]
    fn provider_credential_envelope_over_limit_preserves_existing_bytes() {
        let directory = tempfile::tempdir().expect("synthetic provider directory");
        let path = directory.path().join(".credentials.json");
        let existing = br#"{"account":{"preserve":true}}"#;
        fs::write(&path, existing).expect("seed a readable synthetic sidecar");
        // 800 KiB fits in plaintext, but base64 alone expands it past 1 MiB.
        let replacement = json!({"customApiEndpoint":{"providers":[
            {"id":"one", "apiKey":"x".repeat(800 * 1024)}
        ]}});

        let error = crate::config::write_provider_json(&path, &replacement, true)
            .expect_err("oversized protected provider sidecar must be rejected");
        assert_eq!(
            error.to_string(),
            "protected private credential document exceeded the size limit"
        );
        let after = fs::read(&path).expect("read preserved fixture");
        assert_eq!(after.as_slice(), existing);
    }
}

/// `authLogout` (`src/cli/handlers/auth.ts:321-329`) calls `performLogout`,
/// whose `clearAuthRelatedCaches` (`commands/logout/logout.tsx:51-71`) clears
/// both cached enterprise surfaces: the remote-managed-settings file
/// (`clearRemoteManagedSettingsCache`) and `<config home>/policy-limits.json`
/// (`clearPolicyLimitsCache`, `services/policyLimits/index.ts:595-608`).
/// `/logout` does the same; both verb forms are one logout surface, so a stale
/// enterprise-policy cache must not survive either.
fn logout_command(args: &[String]) -> Result<()> {
    if !args.is_empty() {
        bail!("usage: codeness auth logout");
    }

    let env_sources = configured_environment_sources();
    let config_dir = config_dir()?;
    let removed = logout_oauth_credentials(&config_dir)?;
    let mut removed_managed_key = false;
    if let Ok(paths) = crate::config::SettingsPaths::resolve() {
        removed_managed_key = clear_managed_api_key(&paths)?;
        let remote = crate::remote_settings_sync::settings_path(&paths.legacy_home);
        let _ = crate::remote_settings_sync::delete_settings_file(&remote);
        // `clearPolicyLimitsCache` swallows every unlink error, ENOENT
        // included (`index.ts:603-607`), so a missing cache is not a logout
        // failure.
        let policy = crate::policy_limits::cache_path(&paths.legacy_home);
        let _ = crate::policy_limits::delete_cached_file(&policy);
    }
    println!(
        "{}",
        if removed {
            "Removed Rust OAuth credentials."
        } else if removed_managed_key {
            "Removed managed API key."
        } else {
            "No Rust-persistent credentials are currently managed by CodeNess."
        }
    );
    println!("{LOGOUT_COMPLETION_MARKER}");
    if !env_sources.is_empty() {
        println!(
            "Environment credentials remain configured in the parent shell: {}",
            env_sources.join(", ")
        );
        println!("Unset those variables in your shell to complete logout.");
    }
    Ok(())
}

/// Remove native OAuth credentials and install the upstream logout tombstone
/// while holding the same in-process and cross-process locks as token refresh.
/// A refresh that already owns the lock completes first and is then removed; a
/// refresh arriving later re-reads the now-empty store and cannot recreate the
/// credential from its pre-lock snapshot.
fn logout_oauth_credentials(config_dir: &Path) -> Result<bool> {
    logout_oauth_credentials_with_wait(config_dir, REFRESH_LOCK_WAIT)
}

fn logout_oauth_credentials_with_wait(
    config_dir: &Path,
    lock_wait: std::time::Duration,
) -> Result<bool> {
    let flight = oauth_refresh_flight_lock(config_dir);
    let _flight_guard = flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _process_lock = acquire_refresh_file_lock(config_dir, lock_wait).ok_or_else(|| {
        anyhow::anyhow!(
            "could not coordinate OAuth logout with an in-flight token refresh; credentials were left unchanged"
        )
    })?;
    let oauth_path = config_dir.join("oauth.json");
    let removed = match fs::remove_file(&oauth_path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "could not remove OAuth credentials {}",
                    oauth_path.display()
                )
            });
        }
    };
    mark_upstream_oauth_logged_out(config_dir)?;
    Ok(removed)
}

/// Persist startup profile/account enrichment only while the exact source
/// document is still current. This startup path also performs network I/O
/// outside the refresh lock; without a compare-and-set write, logout could
/// remove `oauth.json` and this stale snapshot could recreate it afterwards.
fn persist_startup_enrichment_if_current(
    config_dir: &Path,
    baseline: &StoredOAuth,
    enriched: &StoredOAuth,
    lock_wait: std::time::Duration,
) -> Result<bool> {
    let flight = oauth_refresh_flight_lock(config_dir);
    let _flight_guard = flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(_process_lock) = acquire_refresh_file_lock(config_dir, lock_wait) else {
        return Ok(false);
    };
    if upstream_oauth_disabled(config_dir) {
        return Ok(false);
    }
    let Ok(current) = read_stored_oauth(config_dir) else {
        return Ok(false);
    };
    if &current != baseline {
        return Ok(false);
    }
    persist_account_info(config_dir, enriched)?;
    Ok(true)
}

/// Persist best-effort OAuth enrichment only while the exact refreshed token
/// that produced it is still the native record. Refresh drops its file lock
/// while making profile/role requests; a separate process can log out during
/// that window. In that case the missing credential and logout tombstone must
/// win, rather than letting stale enrichment recreate oauth.json.
fn persist_oauth_enrichment_if_current(
    config_dir: &Path,
    baseline: &StoredOAuth,
    fresh: &StoredOAuth,
    failed_access_token: &str,
    lock_wait: std::time::Duration,
) -> Result<Option<RefreshedCredential>> {
    let Some(_process_lock) = acquire_refresh_file_lock(config_dir, lock_wait) else {
        // Without the cross-process lock we cannot prove that the credential
        // was not removed or replaced while enrichment was in flight. The
        // fresh token is still returned in memory by the caller; skip this
        // optional metadata write.
        return Ok(None);
    };
    if upstream_oauth_disabled(config_dir) {
        return Ok(None);
    }
    let Ok(current) = read_stored_oauth(config_dir) else {
        return Ok(None);
    };
    if &current == baseline {
        if let Err(error) = persist_account_info(config_dir, fresh) {
            eprintln!(
                "codeness: could not persist the enriched OAuth credential: {error:#}; continuing with the token"
            );
        }
        return Ok(None);
    }
    // Another process may have installed a usable token while enrichment was
    // running. Adopt it if it is still valid; otherwise leave the current
    // document untouched rather than overwriting an unrelated revision.
    Ok(adoptable_credential(&current, failed_access_token))
}

#[cfg(test)]
mod oauth_logout_lock_tests {
    use super::*;

    #[test]
    fn logout_lock_timeout_preserves_credentials_and_does_not_set_tombstone() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let config_dir = directory.path();
        let oauth_path = config_dir.join("oauth.json");
        let marker_path = config_dir.join(UPSTREAM_OAUTH_DISABLED_MARKER);
        let existing = br#"{"access_token":"synthetic-access-token"}"#;
        fs::write(&oauth_path, existing).expect("write synthetic OAuth file");
        let _held_lock = acquire_refresh_file_lock(config_dir, std::time::Duration::ZERO)
            .expect("acquire synthetic refresh lock");

        let error = logout_oauth_credentials_with_wait(config_dir, std::time::Duration::ZERO)
            .expect_err("logout must fail closed when refresh lock is unavailable");

        assert!(
            error
                .to_string()
                .contains("credentials were left unchanged")
        );
        assert_eq!(
            fs::read(&oauth_path).expect("read preserved OAuth file"),
            existing
        );
        assert!(
            !marker_path.exists(),
            "failed logout must not write tombstone"
        );
    }

    #[test]
    fn enrichment_after_logout_does_not_recreate_native_oauth_credentials() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let config_dir = directory.path();
        let oauth_path = config_dir.join("oauth.json");
        let fresh = StoredOAuth {
            access_token: "synthetic-fresh-token".to_owned(),
            refresh_token: Some("synthetic-refresh-token".to_owned()),
            expires_at: Some(1_900_000_000),
            scopes: vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            subscription_type: Some("pro".to_owned()),
            rate_limit_tier: Some("default".to_owned()),
            account: Some(OauthAccountInfo {
                account_uuid: "synthetic-account-uuid".to_owned(),
                email_address: "synthetic@example.invalid".to_owned(),
                ..OauthAccountInfo::default()
            }),
        };
        // The initial refresh write completed before logout acquired the file
        // lock. Profile enrichment is the later write that must be rejected.
        fs::write(
            &oauth_path,
            serde_json::to_vec(&fresh).expect("serialize first refresh result"),
        )
        .expect("write first refresh result");

        assert!(
            logout_oauth_credentials_with_wait(config_dir, std::time::Duration::ZERO)
                .expect("simulate concurrent logout")
        );
        assert!(!oauth_path.exists(), "logout removed the native record");
        assert!(upstream_oauth_disabled(config_dir));

        let adopted = persist_oauth_enrichment_if_current(
            config_dir,
            &fresh,
            &fresh,
            "synthetic-old-token",
            std::time::Duration::ZERO,
        )
        .expect("stale enrichment is skipped, not treated as a refresh failure");

        assert!(adopted.is_none());
        assert!(
            !oauth_path.exists(),
            "late profile enrichment must not recreate credentials after logout"
        );
        assert!(upstream_oauth_disabled(config_dir));
    }

    #[test]
    fn startup_enrichment_after_logout_does_not_recreate_native_oauth_credentials() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let config_dir = directory.path();
        let oauth_path = config_dir.join("oauth.json");
        let baseline = StoredOAuth {
            access_token: "startup-enrichment-access-token".to_owned(),
            refresh_token: Some("startup-enrichment-refresh-token".to_owned()),
            expires_at: Some(1_900_000_000),
            scopes: vec![
                "user:profile".to_owned(),
                CLAUDE_AI_INFERENCE_SCOPE.to_owned(),
            ],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        let mut enriched = baseline.clone();
        enriched.subscription_type = Some("pro".to_owned());
        enriched.rate_limit_tier = Some("default".to_owned());
        enriched.account = Some(OauthAccountInfo {
            account_uuid: "startup-account-uuid".to_owned(),
            email_address: "startup@example.invalid".to_owned(),
            ..OauthAccountInfo::default()
        });
        fs::write(
            &oauth_path,
            serde_json::to_vec(&baseline).expect("serialize startup baseline"),
        )
        .expect("write startup baseline");

        assert!(
            logout_oauth_credentials_with_wait(config_dir, std::time::Duration::ZERO)
                .expect("simulate logout during startup enrichment")
        );
        assert!(!oauth_path.exists());
        assert!(upstream_oauth_disabled(config_dir));

        assert!(
            !persist_startup_enrichment_if_current(
                config_dir,
                &baseline,
                &enriched,
                std::time::Duration::ZERO,
            )
            .expect("stale startup enrichment should be skipped")
        );
        assert!(
            !oauth_path.exists(),
            "stale startup metadata must not recreate oauth.json"
        );
        assert!(upstream_oauth_disabled(config_dir));
    }

    #[test]
    fn successful_login_clears_tombstone_while_holding_refresh_lock() {
        let directory = tempfile::tempdir().expect("synthetic OAuth directory");
        let config_dir = directory.path();
        let stored = StoredOAuth {
            access_token: "new-login-access-token".to_owned(),
            refresh_token: Some("new-login-refresh-token".to_owned()),
            expires_at: Some(1_900_000_000),
            scopes: vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        mark_upstream_oauth_logged_out(config_dir).expect("write prior logout tombstone");

        persist_oauth_login_at(config_dir, &stored, std::time::Duration::ZERO)
            .expect("new successful login clears tombstone");

        let current = read_stored_oauth(config_dir).expect("read login credential");
        assert_eq!(current.access_token, stored.access_token);
        assert!(!upstream_oauth_disabled(config_dir));
    }
}

/// Inspect only names and presence bits; never return credential contents.
pub fn inspect() -> Result<AuthStatus> {
    let config_dir = config_dir()?;
    let provider = read_provider(&config_dir)?;
    // Native OAuth remains usable on every route. A Claude Code sign-in at the
    // standard location is also usable on the first-party route; report both so
    // `auth status` and the first-run banner agree with the request path.
    let stored_record = request_usable_oauth_record(&config_dir);
    let stored = stored_record.as_ref().map(|(record, _)| record);
    let persistent_credentials = stored.is_some();

    let mut candidates = vec!["CODENESS_API_KEY"];
    if let Some(name) = provider.api_key_env.as_deref()
        && is_safe_env_name(name)
    {
        candidates.push(name);
    }
    match provider.format.as_str() {
        "anthropic" => candidates.push("ANTHROPIC_API_KEY"),
        "openai" | "openai_responses" => candidates.push("OPENAI_API_KEY"),
        _ => {}
    }

    let api_key_source = candidates
        .iter()
        .find_map(|name| non_empty_env(name).then(|| (*name).to_owned()));
    // `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` is deliberately NOT a
    // candidate: the Rust provider never reads a file descriptor for it
    // (`anthropic_api_key_with_source` documents "no Rust equivalent", and
    // `SettingsResolver` only consults `CLAUDE_CODE_OAUTH_TOKEN` /
    // `ANTHROPIC_AUTH_TOKEN` / `oauth.json`). Counting it here reported
    // `logged_in: true` for a credential the next request could not use.
    // It remains listed by `configured_environment_sources` for logout
    // messaging, where "set in the environment" — not "usable" — is the
    // question.
    let oauth_token_source = ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .find_map(|name| non_empty_env(name).then(|| (*name).to_owned()));

    let (auth_method, logged_in) = if api_key_source.is_some() {
        ("api_key".to_owned(), true)
    } else if oauth_token_source.is_some() {
        ("oauth_token".to_owned(), true)
    } else if persistent_credentials {
        ("stored_credentials".to_owned(), true)
    } else {
        ("none".to_owned(), false)
    };
    let oauth_token_source = oauth_token_source.or_else(|| {
        stored_record
            .as_ref()
            .map(|(_, source)| (*source).to_owned())
    });
    let oauth_supported = oauth_token_source.is_some();

    // Legacy `auth status --json` only attaches `subscriptionType` to the
    // claude.ai arm (`auth.ts:309-314`), sourced from the stored OAuth token
    // (`getSubscriptionType`, `auth.ts:1666-1681`). Legacy's `authMethod`
    // mapping (`auth.ts:247-260`) uses `claude.ai` for either the stored
    // OAuth token or a `/login managed key`; Rust's `stored_credentials` is
    // the stored-OAuth equivalent. The 3P / external-token /
    // external-API-key legs of `isAnthropicAuthEnabled` (`auth.ts:101-149`)
    // null the tier out in legacy, so only the stored-credentials method
    // carries one here. With an env OAuth token the run is `oauth_token` and
    // the legacy token record is synthesized with `subscriptionType: null`
    // (`auth.ts:1264-1274`), so `None` is the faithful answer there too.
    let subscription_type = (auth_method == "stored_credentials")
        .then(|| {
            stored
                .as_ref()
                .and_then(|record| record.subscription_type.clone())
        })
        .flatten();

    Ok(AuthStatus {
        logged_in,
        auth_method,
        api_provider: provider.format,
        api_key_source,
        oauth_token_source,
        subscription_type,
        oauth_supported,
        persistent_credentials,
        config_dir: config_dir.display().to_string(),
    })
}

fn read_stored_oauth(config_dir: &Path) -> Result<StoredOAuth> {
    let path = config_dir.join("oauth.json");
    let contents = read_private_credential_file_zeroizing(
        &path,
        crate::config::MAX_OAUTH_FILE_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )?;
    serde_json::from_slice(&contents).with_context(|| {
        format!(
            "invalid OAuth credentials {}; run `codeness auth login` to replace the file",
            path.display()
        )
    })
}

fn stored_oauth_is_usable(value: &StoredOAuth) -> bool {
    !value.access_token.trim().is_empty() && !oauth_expired(value.expires_at)
}

/// Claude Code's own config home, read-only.
///
/// `$CLAUDE_CONFIG_DIR` is Claude Code's documented relocation knob and wins
/// outright. With it unset, the default `~/.claude` is consulted only when this
/// process is not pinned to an isolated `CodeNess` home: `$CODENESS_CONFIG_DIR`
/// means "do not borrow another user's default home", the same rule
/// `SettingsResolver::codeness_root` applies to `~/.codeness`.
fn upstream_claude_config_home() -> Option<PathBuf> {
    if let Some(value) = env::var_os("CLAUDE_CONFIG_DIR") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    if env::var_os("CODENESS_CONFIG_DIR").is_some() {
        return None;
    }

    crate::config::home_dir().map(|home| home.join(".claude"))
}

fn same_path(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase()
    };
    normalize(left) == normalize(right)
}

fn upstream_oauth_disabled(config_dir: &Path) -> bool {
    config_dir.join(UPSTREAM_OAUTH_DISABLED_MARKER).is_file()
}

/// Persist the native tombstone that keeps a later process from borrowing
/// Claude Code's credential again after `auth logout`.
pub(crate) fn mark_upstream_oauth_logged_out(config_dir: &Path) -> Result<()> {
    fs::create_dir_all(config_dir).with_context(|| {
        format!(
            "could not create the native config directory {}",
            config_dir.display()
        )
    })?;
    let path = config_dir.join(UPSTREAM_OAUTH_DISABLED_MARKER);
    fs::write(&path, UPSTREAM_OAUTH_DISABLED_CONTENTS)
        .with_context(|| format!("could not write {}", path.display()))
}

/// Clear the native tombstone after a successful login/authenticate path.
pub(crate) fn clear_upstream_oauth_logged_out(config_dir: &Path) -> Result<()> {
    let path = config_dir.join(UPSTREAM_OAUTH_DISABLED_MARKER);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("could not remove {}", path.display())),
    }
}

fn usable_for_inference(record: &StoredOAuth) -> bool {
    stored_oauth_is_usable(record)
        && !oauth_expired_with_buffer(record.expires_at)
        && should_use_claude_ai_auth(&record.scopes)
}

/// Parse every record Claude Code keeps in `home`, preserving its file
/// provenance. Readers apply usability checks before selecting a record; this
/// is what prevents an expired/empty `oauth.json` from masking a valid wrapped
/// `.credentials.json`.
fn read_upstream_oauth_records(home: &Path) -> Vec<LocatedOAuth> {
    let mut records = Vec::new();
    for (name, provenance) in [
        ("oauth.json", OAuthProvenance::ClaudeCodeOauthJson),
        (
            ".credentials.json",
            OAuthProvenance::ClaudeCodeCredentialsJson,
        ),
    ] {
        let path = home.join(name);
        let Ok(contents) = read_private_credential_file_zeroizing(
            &path,
            MAX_UPSTREAM_OAUTH_BYTES,
            "Claude Code credentials",
            "sign in with Claude Code again",
        ) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&contents) else {
            continue;
        };
        let value = credential_document::ZeroizingJsonValue::new(value);
        let target = if provenance == OAuthProvenance::ClaudeCodeCredentialsJson {
            value.get("claudeAiOauth").unwrap_or(&*value)
        } else {
            &*value
        };
        if let Ok(record) = StoredOAuth::deserialize(target) {
            records.push(LocatedOAuth { record, provenance });
        }
    }
    records
}

fn find_upstream_oauth_record(
    home: &Path,
    usable: impl Fn(&StoredOAuth) -> bool,
) -> Option<LocatedOAuth> {
    read_upstream_oauth_records(home)
        .into_iter()
        .find(|located| usable(&located.record))
}

/// The first usable upstream record, respecting the native logout tombstone.
fn upstream_oauth_record(
    config_dir: &Path,
    usable: impl Fn(&StoredOAuth) -> bool,
) -> Option<LocatedOAuth> {
    if upstream_oauth_disabled(config_dir) {
        return None;
    }
    let home = upstream_claude_config_home()?;
    if same_path(&home, config_dir) {
        return None;
    }
    find_upstream_oauth_record(&home, usable)
}

/// The native record plus every upstream candidate, native first. Refresh uses
/// this to adopt a concurrent refresh or to exchange the first refreshable
/// record without duplicating the file-order/usability rules.
fn oauth_candidates(config_dir: &Path) -> Vec<LocatedOAuth> {
    let mut candidates = Vec::new();
    if let Ok(record) = read_stored_oauth(config_dir) {
        candidates.push(LocatedOAuth {
            record,
            provenance: OAuthProvenance::NativeOauthJson,
        });
    }
    if !upstream_oauth_disabled(config_dir)
        && let Some(home) = upstream_claude_config_home()
        && !same_path(&home, config_dir)
    {
        candidates.extend(read_upstream_oauth_records(&home));
    }
    candidates
}

/// The first usable OAuth record for this session, with its provenance.
///
/// The Rust-native `oauth.json` in [`config_dir`] owns the credential when it
/// has one. Otherwise an existing Claude Code sign-in at
/// [`upstream_claude_config_home`] is reused, so a user who already
/// authenticated Claude Code is not asked to sign in again. This general-purpose
/// reader has no base-URL gate; request/status callers use
/// [`request_usable_oauth_record`] to gate only the upstream fallback.
fn usable_oauth_record(config_dir: &Path) -> Option<(StoredOAuth, &'static str)> {
    if let Ok(record) = read_stored_oauth(config_dir) {
        if stored_oauth_is_usable(&record) {
            return Some((record, "Rust oauth.json"));
        }
    }
    let located = upstream_oauth_record(config_dir, usable_for_inference)?;
    Some((located.record, located.provenance.label()))
}

/// Request/status OAuth lookup. Native `oauth.json` is checked without a
/// base-URL gate. Only after it is missing or unusable does the environment URL
/// policy apply to the upstream Claude Code fallback. Explicit environment
/// OAuth is handled separately by the callers and keeps its custom-URL exemption.
fn request_usable_oauth_record(config_dir: &Path) -> Option<(StoredOAuth, &'static str)> {
    if let Ok(record) = read_stored_oauth(config_dir) {
        if stored_oauth_is_usable(&record) {
            return Some((record, "Rust oauth.json"));
        }
    }
    if !crate::config::environment_stored_oauth_base_url_is_allowed() {
        return None;
    }
    let located = upstream_oauth_record(config_dir, usable_for_inference)?;
    Some((located.record, located.provenance.label()))
}

#[cfg(test)]
mod stored_oauth_base_url_tests {
    use super::*;
    use std::{ffi::OsString, path::Path, sync::MutexGuard};

    const ENV_NAMES: &[&str] = &[
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "CODENESS_BEDROCK_BEARER_TOKEN",
        "CODENESS_VERTEX_ACCESS_TOKEN",
        "CODENESS_BASE_URL",
        "CODENESS_API_FORMAT",
        "CODENESS_PROVIDER",
        "OPENAI_BASE_URL",
        "GEMINI_BASE_URL",
        "BEDROCK_BASE_URL",
        "VERTEX_BASE_URL",
        "CLAUDE_CODE_COMPATIBLE_API_PROVIDER",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_REMOTE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SIMPLE",
        "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
        "COO_RUNNING_ON_HOMESPACE",
        "CI",
        "NODE_ENV",
        "USER_TYPE",
        "CODENESS_CONFIG_DIR",
        "CLAUDE_CONFIG_DIR",
        "USERPROFILE",
        "HOME",
    ];

    struct IsolatedEnvironment {
        saved: Vec<(&'static str, Option<OsString>)>,
        allowed_sources: Vec<crate::config::SettingSource>,
        _lock: MutexGuard<'static, ()>,
    }

    impl IsolatedEnvironment {
        fn new() -> Self {
            let lock = crate::env_guard::lock_test_env();
            let saved = ENV_NAMES
                .iter()
                .map(|name| (*name, env::var_os(name)))
                .collect();
            for name in ENV_NAMES {
                // SAFETY: the binary-wide test environment lock is held.
                unsafe { env::remove_var(name) };
            }
            let allowed_sources = crate::config::allowed_setting_sources();
            crate::config::set_allowed_setting_sources(&[]);
            Self {
                saved,
                allowed_sources,
                _lock: lock,
            }
        }

        fn set(&self, name: &str, value: &str) {
            // SAFETY: this guard owns the binary-wide test environment lock.
            unsafe { env::set_var(name, value) };
        }

        fn set_path(&self, name: &str, value: &Path) {
            // SAFETY: this guard owns the binary-wide test environment lock.
            unsafe { env::set_var(name, value) };
        }

        fn remove(&self, name: &str) {
            // SAFETY: this guard owns the binary-wide test environment lock.
            unsafe { env::remove_var(name) };
        }
    }

    impl Drop for IsolatedEnvironment {
        fn drop(&mut self) {
            for (name, value) in self.saved.drain(..) {
                // SAFETY: the lock is still owned by self while values restore.
                match value {
                    Some(value) => unsafe { env::set_var(name, value) },
                    None => unsafe { env::remove_var(name) },
                }
            }
            crate::config::set_allowed_setting_sources(&self.allowed_sources);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum StoredLocation {
        Native,
        Upstream,
    }

    impl StoredLocation {
        fn token(self) -> &'static str {
            match self {
                Self::Native => "synthetic-native-oauth",
                Self::Upstream => "synthetic-upstream-oauth",
            }
        }

        fn source(self) -> &'static str {
            match self {
                Self::Native => "Rust oauth.json",
                Self::Upstream => "Claude Code oauth",
            }
        }

        fn is_available(self, upstream_allowed: bool) -> bool {
            match self {
                Self::Native => true,
                Self::Upstream => upstream_allowed,
            }
        }

        fn write(self, native: &Path, upstream: &Path) {
            std::fs::create_dir_all(native).expect("native config dir");
            std::fs::create_dir_all(upstream).expect("upstream config dir");
            std::fs::write(native.join("config.json"), "{}").expect("synthetic config");
            match self {
                Self::Native => std::fs::write(
                    native.join("oauth.json"),
                    format!(
                        r#"{{"access_token":"{}","scopes":["user:inference"]}}"#,
                        self.token()
                    ),
                )
                .expect("synthetic native OAuth"),
                Self::Upstream => std::fs::write(
                    upstream.join(".credentials.json"),
                    format!(
                        r#"{{"claudeAiOauth":{{"accessToken":"{}","scopes":["user:inference"]}}}}"#,
                        self.token()
                    ),
                )
                .expect("synthetic upstream OAuth"),
            }
        }
    }

    fn synthetic_paths(
        root: &Path,
        native: &Path,
        upstream: &Path,
    ) -> crate::config::SettingsPaths {
        crate::config::SettingsPaths::from_parts(
            native,
            upstream,
            root.join("cwd"),
            root.join("managed"),
        )
    }

    #[test]
    fn stored_oauth_base_url_policy_cases() {
        for (base_url, expected) in [
            ("https://api.anthropic.com", true),
            ("https://api.anthropic.com/v1", true),
            ("https://api.anthropic.com/v1/", true),
            ("https://api.anthropic.com:443/v1", true),
            ("http://api.anthropic.com", false),
            ("https://api.anthropic.com:444", false),
            ("https://api.anthropic.com.evil.test", false),
            ("https://user@api.anthropic.com", false),
            ("https://api.anthropic.com?next=proxy.test", false),
            ("https://api.anthropic.com#proxy.test", false),
            ("https://api.anthropic.com/proxy", false),
            ("https://proxy.example.test", false),
            ("", false),
        ] {
            assert_eq!(
                crate::config::upstream_oauth_base_url_is_allowed(base_url),
                expected,
                "base URL {base_url:?}"
            );
        }
    }

    #[test]
    fn stored_oauth_matrix_matches_status_preflight_and_request() {
        let environment = IsolatedEnvironment::new();
        let base_cases = [
            ("default", None, None, true),
            (
                "first-party",
                None,
                Some("https://api.anthropic.com/v1"),
                true,
            ),
            ("custom", None, Some("https://proxy.example.test"), false),
            ("empty", None, Some(""), false),
            (
                "codeness-custom-precedence",
                Some("https://proxy.example.test"),
                Some("https://api.anthropic.com"),
                false,
            ),
            (
                "codeness-first-party-precedence",
                Some("https://api.anthropic.com"),
                Some("https://proxy.example.test"),
                true,
            ),
        ];
        let environment_cases = [
            None,
            Some(("CLAUDE_CODE_OAUTH_TOKEN", "synthetic-claude-env-oauth")),
            Some(("ANTHROPIC_AUTH_TOKEN", "synthetic-anthropic-env-oauth")),
        ];

        for (base_label, codeness_base_url, anthropic_base_url, upstream_allowed) in base_cases {
            for stored in [StoredLocation::Native, StoredLocation::Upstream] {
                for environment_oauth in environment_cases {
                    let root = tempfile::tempdir().expect("synthetic test root");
                    let native = root.path().join("codeness");
                    let upstream = root.path().join("claude");
                    stored.write(&native, &upstream);
                    let paths = synthetic_paths(root.path(), &native, &upstream);
                    let case = format!(
                        "base={base_label}, stored={stored:?}, environment={environment_oauth:?}"
                    );

                    for name in [
                        "CODENESS_BASE_URL",
                        "ANTHROPIC_BASE_URL",
                        "CLAUDE_CODE_OAUTH_TOKEN",
                        "ANTHROPIC_AUTH_TOKEN",
                    ] {
                        environment.remove(name);
                    }
                    if let Some(base_url) = codeness_base_url {
                        environment.set("CODENESS_BASE_URL", base_url);
                    }
                    if let Some(base_url) = anthropic_base_url {
                        environment.set("ANTHROPIC_BASE_URL", base_url);
                    }
                    if let Some((name, token)) = environment_oauth {
                        environment.set(name, token);
                    }
                    environment.set_path("CODENESS_CONFIG_DIR", &native);
                    environment.set_path("CLAUDE_CONFIG_DIR", &upstream);
                    environment.set_path("USERPROFILE", root.path());
                    environment.set_path("HOME", root.path());

                    let effective_base_url = codeness_base_url
                        .or(anthropic_base_url)
                        .unwrap_or(crate::config::DEFAULT_ANTHROPIC_BASE_URL);
                    let stored_available = stored.is_available(upstream_allowed);
                    assert_eq!(
                        crate::config::environment_stored_oauth_base_url_is_allowed(),
                        upstream_allowed,
                        "{case}"
                    );
                    let request_credential =
                        crate::config::anthropic_oauth_credential(effective_base_url, || {
                            Some(native.clone())
                        });
                    let status = inspect().expect(&case);
                    let token_source = auth_token_source(false, &paths, &native);
                    let turn_has_credential =
                        turn_has_credential(false, false, &paths, &native, false);
                    let expected = environment_oauth
                        .map(|(_, token)| token.to_owned())
                        .or_else(|| stored_available.then(|| stored.token().to_owned()));
                    let expected_oauth_source = environment_oauth
                        .map(|(name, _)| name)
                        .or_else(|| stored_available.then(|| stored.source()));
                    let expected_source = environment_oauth.map_or(
                        if stored_available {
                            "claude.ai"
                        } else {
                            "none"
                        },
                        |(name, _)| name,
                    );
                    let expected_method = if environment_oauth.is_some() {
                        "oauth_token"
                    } else if stored_available {
                        "stored_credentials"
                    } else {
                        "none"
                    };

                    assert_eq!(request_credential, expected, "{case}");
                    assert_eq!(token_source, expected_source, "{case}");
                    assert_eq!(turn_has_credential, expected.is_some(), "{case}");
                    assert_eq!(status.logged_in, expected.is_some(), "{case}");
                    assert_eq!(status.auth_method, expected_method, "{case}");
                    assert_eq!(status.api_key_source, None, "{case}");
                    assert_eq!(status.persistent_credentials, stored_available, "{case}");
                    assert_eq!(status.oauth_supported, expected.is_some(), "{case}");
                    assert_eq!(
                        status.oauth_token_source.as_deref(),
                        expected_oauth_source,
                        "{case}"
                    );
                    assert_eq!(
                        usable_oauth_record(&native)
                            .map(|(record, _)| record.access_token.clone())
                            .as_deref(),
                        Some(stored.token()),
                        "general-purpose reader must remain ungated: {case}"
                    );
                }
            }
        }
    }

    #[test]
    fn native_oauth_shapes_and_expiry_match_status_preflight_and_request() {
        const TOKEN: &str = "synthetic-native-shape-oauth";
        let environment = IsolatedEnvironment::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("test time after Unix epoch")
            .as_secs();
        let future = now + 3_600;
        let cases = [
            (
                "snake-case",
                serde_json::json!({
                    "access_token": TOKEN,
                    "refresh_token": "synthetic-refresh",
                    "expires_at": future,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "camel-case-milliseconds",
                serde_json::json!({
                    "accessToken": TOKEN,
                    "refreshToken": "synthetic-refresh",
                    "expiresAt": future * 1_000,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "string-scopes",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": future,
                    "scopes": "user:profile user:inference",
                }),
                true,
            ),
            (
                "mixed-scope-array",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": future,
                    "scopes": ["user:inference", 1, null],
                }),
                true,
            ),
            (
                "missing-expiry",
                serde_json::json!({
                    "access_token": TOKEN,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "inside-expiry-buffer",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": now + 60,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "at-refresh-buffer-boundary",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": now + 300,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "outside-refresh-buffer",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": now + 301,
                    "scopes": ["user:inference"],
                }),
                true,
            ),
            (
                "at-expiry-boundary",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": now,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
            (
                "expired-snake-case",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expires_at": now - 1,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
            (
                "expired-camel-case-field",
                serde_json::json!({
                    "access_token": TOKEN,
                    "expiresAt": (now - 1) * 1_000,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
            (
                "duplicate-token-aliases",
                serde_json::json!({
                    "access_token": TOKEN,
                    "accessToken": "synthetic-other-token",
                    "expires_at": future,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
            (
                "missing-token",
                serde_json::json!({
                    "expires_at": future,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
            (
                "empty-token",
                serde_json::json!({
                    "access_token": " ",
                    "expires_at": future,
                    "scopes": ["user:inference"],
                }),
                false,
            ),
        ];

        for (label, document, available) in cases {
            for base_url in [
                crate::config::DEFAULT_ANTHROPIC_BASE_URL,
                "https://proxy.example.test",
            ] {
                let root = tempfile::tempdir().expect("native OAuth shape root");
                let native = root.path().join("codeness");
                let upstream = root.path().join("claude");
                fs::create_dir_all(&native).expect("native config directory");
                fs::write(native.join("config.json"), "{}").expect("native config");
                fs::write(
                    native.join("oauth.json"),
                    serde_json::to_vec(&document).expect("native OAuth shape fixture"),
                )
                .expect("write native OAuth shape fixture");
                let paths = synthetic_paths(root.path(), &native, &upstream);
                environment.set("CODENESS_BASE_URL", base_url);
                environment.set_path("CODENESS_CONFIG_DIR", &native);
                environment.set_path("CLAUDE_CONFIG_DIR", &upstream);
                environment.set_path("USERPROFILE", root.path());
                environment.set_path("HOME", root.path());
                let case = format!("shape={label}, base={base_url}");
                let expected = available.then_some(TOKEN);

                let credential =
                    crate::config::anthropic_oauth_credential(base_url, || Some(native.clone()));
                let status = inspect().expect(&case);
                assert_eq!(credential.as_deref(), expected, "{case}");
                assert_eq!(status.logged_in, available, "{case}");
                assert_eq!(status.persistent_credentials, available, "{case}");
                assert_eq!(status.oauth_supported, available, "{case}");
                assert_eq!(
                    auth_token_source(false, &paths, &native),
                    if available { "claude.ai" } else { "none" },
                    "{case}"
                );
                assert_eq!(
                    turn_has_credential(false, false, &paths, &native, false),
                    available,
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn native_store_wins_when_upstream_store_is_also_present() {
        let environment = IsolatedEnvironment::new();
        let root = tempfile::tempdir().expect("synthetic test root");
        let native = root.path().join("codeness");
        let upstream = root.path().join("claude");
        StoredLocation::Native.write(&native, &upstream);
        StoredLocation::Upstream.write(&native, &upstream);
        let paths = synthetic_paths(root.path(), &native, &upstream);
        environment.set("CODENESS_BASE_URL", "https://proxy.example.test");
        environment.set_path("CODENESS_CONFIG_DIR", &native);
        environment.set_path("CLAUDE_CONFIG_DIR", &upstream);
        environment.set_path("USERPROFILE", root.path());
        environment.set_path("HOME", root.path());

        let credential =
            crate::config::anthropic_oauth_credential("https://proxy.example.test", || {
                Some(native.clone())
            });
        let status = inspect().expect("native and upstream stores");
        let (record, source) = request_usable_oauth_record(&native).expect("native record");

        assert_eq!(credential.as_deref(), Some(StoredLocation::Native.token()));
        assert_eq!(record.access_token, StoredLocation::Native.token());
        assert_eq!(source, "Rust oauth.json");
        assert_eq!(
            status.oauth_token_source.as_deref(),
            Some("Rust oauth.json")
        );
        assert_eq!(status.auth_method, "stored_credentials");
        assert!(status.logged_in);
        assert!(status.oauth_supported);
        assert!(status.persistent_credentials);
        assert_eq!(auth_token_source(false, &paths, &native), "claude.ai");
        assert!(turn_has_credential(false, false, &paths, &native, false));
    }

    #[test]
    fn environment_oauth_does_not_resolve_config_home() {
        let environment = IsolatedEnvironment::new();
        for (name, token) in [
            ("CLAUDE_CODE_OAUTH_TOKEN", "synthetic-claude-env-oauth"),
            ("ANTHROPIC_AUTH_TOKEN", "synthetic-anthropic-env-oauth"),
        ] {
            environment.set(name, token);
            let credential = crate::config::anthropic_oauth_credential("", || {
                panic!("environment OAuth must not resolve a config home")
            });
            assert_eq!(credential.as_deref(), Some(token), "environment {name}");
            environment.remove(name);
        }
    }
}

/// An access token inherited from Claude Code's config home, if any.
///
/// `SettingsResolver` uses this after its own `oauth.json` read so the request
/// credential matches what [`turn_has_credential`] already accepted. Its caller
/// applies the base-URL predicate to this upstream fallback; native OAuth is
/// resolved separately without that predicate.
pub(crate) fn upstream_oauth_token(config_dir: &Path) -> Option<String> {
    upstream_oauth_record(config_dir, usable_for_inference)
        .map(|located| located.record.access_token.clone())
}

/// A usable native access token with the same parsing and expiry policy as
/// authentication status and preflight.
pub(crate) fn native_oauth_token(config_dir: &Path) -> Option<String> {
    let record = read_stored_oauth(config_dir).ok()?;
    stored_oauth_is_usable(&record).then(|| record.access_token.clone())
}

/// Legacy `getBridgeAccessToken` (`src/bridge/bridgeConfig.ts:38-40`): the
/// ant-only `CLAUDE_BRIDGE_OAUTH_TOKEN` override first, then the stored
/// OAuth access token. `None` means "not logged in" — callers must fail
/// loudly rather than registering anonymously.
pub(crate) fn stored_access_token(config_dir: &Path) -> Option<String> {
    if std::env::var("USER_TYPE").ok().as_deref() == Some("ant")
        && let Ok(token) = std::env::var("CLAUDE_BRIDGE_OAUTH_TOKEN")
        && !token.trim().is_empty()
    {
        return Some(token);
    }
    usable_oauth_record(config_dir).map(|(record, _)| record.access_token.clone())
}

/// The Claude OAuth token that may be placed in a repository secret for CI.
///
/// This is deliberately separate from [`stored_access_token`]: that reader is
/// used for local transports and does not reject an expired record. A CI secret
/// is long-lived, so an expired local access token would fail only after the
/// workflow runs. The environment override wins, matching every other OAuth
/// credential reader in this module.
pub(crate) fn claude_oauth_token_for_ci(config_dir: &Path) -> Result<String> {
    if let Ok(token) = env::var("CLAUDE_CODE_OAUTH_TOKEN")
        && !token.trim().is_empty()
    {
        validate_oauth_token_value(&token, "CLAUDE_CODE_OAUTH_TOKEN")?;
        return Ok(token);
    }
    let stored = read_stored_oauth(config_dir).with_context(|| {
        "no Claude OAuth token is available; run `codeness auth login` or set \
         CLAUDE_CODE_OAUTH_TOKEN"
    })?;
    let token = validate_oauth_token_value(&stored.access_token, "stored access_token")?;
    if oauth_expired_with_buffer(stored.expires_at) {
        bail!("the stored Claude OAuth token is expired; run `codeness auth login` again");
    }
    if !should_use_claude_ai_auth(&stored.scopes) {
        bail!(
            "the stored OAuth credential is not a Claude inference token; run \
             `codeness auth login` again"
        );
    }
    Ok(token.to_owned())
}

/// Legacy `getClaudeAIOAuthTokens()` (`src/utils/auth.ts:1259-1310`) for the
/// settings-sync service: the environment token first (inference-only, exactly
/// the synthetic scopes legacy assigns at `:1264-1273`), then the stored
/// `oauth.json` record. `--bare` (`CLAUDE_CODE_SIMPLE`) returns `None` because
/// legacy's accessor refuses OAuth in that mode (`:1261`). The file-descriptor
/// token source is not read: this port has no descriptor transport (see the
/// `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` note above).
pub(crate) fn settings_sync_oauth_tokens(config_dir: &Path) -> Option<(String, Vec<String>)> {
    if crate::config::env_truthy("CLAUDE_CODE_SIMPLE") {
        return None;
    }
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        && !token.trim().is_empty()
    {
        return Some((token, vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()]));
    }
    usable_oauth_record(config_dir)
        .map(|(record, _)| (record.access_token.clone(), record.scopes.clone()))
}

fn oauth_expired(expires_at: Option<u64>) -> bool {
    expires_at.is_some_and(|expires_at| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| now.as_secs() >= expires_at)
    })
}

fn configured_environment_sources() -> Vec<String> {
    let mut sources = BTreeSet::new();
    for name in [
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        if non_empty_env(name) {
            sources.insert(name.to_owned());
        }
    }
    if let Ok(dir) = config_dir() {
        if let Ok(provider) = read_provider(&dir) {
            if let Some(name) = provider.api_key_env {
                if is_safe_env_name(&name) && non_empty_env(&name) {
                    sources.insert(name);
                }
            }
        }
    }
    sources.into_iter().collect()
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    if let Some(value) = env::var_os("CODENESS_CONFIG_DIR") {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Ok(path);
        }
    }
    crate::config::home_dir()
        .map(|path| path.join(".codeness"))
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")
}

/// Read the provider view of `config.json`, recovering from a corrupt file.
///
/// `codeness auth status` used to exit 1 with `invalid configuration JSON …` on a
/// malformed config — the one command a user reaches for while diagnosing a
/// broken config was itself bricked by it. Legacy's `getConfig`
/// (`src/utils/config.ts:1470-1621`) never throws for a malformed file, so this
/// read now goes through [`crate::config::read_config_document_or_default`]:
/// warning + backup, then an empty document, which is what a missing file
/// already produced.
fn read_provider(config_dir: &Path) -> Result<ProviderInfo> {
    let path = config_dir.join("config.json");
    // `read_config_document_or_default` yields `Null` for a missing or corrupt
    // file; this reader's callers index into an object, so normalise to `{}`.
    let value =
        match crate::config::read_config_document_or_default(&path, &config_dir.join("backups")) {
            serde_json::Value::Null => serde_json::Value::Object(serde_json::Map::new()),
            other => other,
        };

    let format = value
        .get("api_format")
        .and_then(serde_json::Value::as_str)
        .map_or_else(|| "anthropic".to_owned(), normalize_format);
    let mut api_key_env = None;
    if let Some(providers) = value.get("providers").and_then(serde_json::Value::as_array) {
        let selected_id = value
            .get("current_provider_id")
            .and_then(serde_json::Value::as_str);
        let selected = selected_id.and_then(|id| {
            providers
                .iter()
                .find(|provider| provider.get("id").and_then(serde_json::Value::as_str) == Some(id))
        });
        if let Some(provider) = selected {
            let provider_format = provider
                .get("api_format")
                .and_then(serde_json::Value::as_str)
                .map(normalize_format);
            let selected_format = provider_format.unwrap_or_else(|| format.clone());
            let selected_env = provider
                .get("api_key_env")
                .and_then(serde_json::Value::as_str)
                .filter(|name| is_safe_env_name(name))
                .map(str::to_owned);
            return Ok(ProviderInfo {
                format: selected_format,
                api_key_env: selected_env,
            });
        }
    }
    if let Some(name) = value
        .get("api_key_env")
        .and_then(serde_json::Value::as_str)
        .filter(|name| is_safe_env_name(name))
    {
        api_key_env = Some(name.to_owned());
    }
    Ok(ProviderInfo {
        format,
        api_key_env,
    })
}

fn normalize_format(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "openai" => "openai".to_owned(),
        "openai-responses" | "openai_responses" => "openai_responses".to_owned(),
        _ => "anthropic".to_owned(),
    }
}

/// The loopback carve-out used by both OAuth leg guards. Extracted from
/// [`validate_oauth_endpoint`], which had this exact set inline, so the authorize
/// leg reuses the token leg's policy instead of inventing a second one that could
/// drift. Matching is on the `url` crate's `host_str()` form, which keeps the
/// brackets on an IPv6 literal (`http://[::1]:4000/` → `"[::1]"`), hence both the
/// bare and bracketed spellings.
fn is_loopback_oauth_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn validate_oauth_endpoint(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value).context("invalid OAuth token URL")?;
    // WHATWG special-URL parsing accepts slash and backslash variants such as
    // https:/@host and normalizes an empty user-info delimiter away. Inspect
    // the raw authority after the scheme so those spellings cannot bypass the
    // credential delimiter check.
    let has_userinfo_delimiter = value
        .split_once(':')
        .map(|(_, after_scheme)| {
            // The WHATWG parser ignores ASCII tabs and newlines. Remove only
            // those bytes for this raw-authority security check so a split
            // user-info delimiter stays visible without changing how valid
            // URL path bytes are interpreted.
            let authority = after_scheme
                .chars()
                .filter(|character| !matches!(*character, '\t' | '\n' | '\r'))
                .collect::<String>();
            authority
                .trim_start_matches(['/', '\\'])
                .split(['/', '\\', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
        .unwrap_or(false);
    if url.query().is_some()
        || url.fragment().is_some()
        || has_userinfo_delimiter
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("OAuth token URL cannot contain credentials, a query, or a fragment");
    }
    if url.scheme() != "https"
        && !(url.scheme() == "http" && is_loopback_oauth_host(url.host_str().unwrap_or("")))
    {
        bail!("OAuth token URL must use HTTPS (HTTP is allowed only for localhost)");
    }
    Ok(url)
}

fn read_limited_body(
    reader: impl Read,
    content_length: Option<u64>,
    limit: usize,
    what: &str,
) -> Result<Vec<u8>> {
    if content_length.is_some_and(|length| length > limit as u64) {
        bail!("{what} response exceeded the {limit}-byte limit");
    }
    let mut body = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut body)
        .with_context(|| format!("could not read the {what} response"))?;
    if body.len() > limit {
        bail!("{what} response exceeded the {limit}-byte limit");
    }
    Ok(body)
}

fn read_oauth_json_response(
    response: reqwest::blocking::Response,
) -> Result<(reqwest::StatusCode, serde_json::Value)> {
    let status = response.status();
    let content_length = response.content_length();
    let body = read_limited_body(
        response,
        content_length,
        MAX_OAUTH_RESPONSE_BYTES,
        "OAuth token endpoint",
    )?;
    let value =
        serde_json::from_slice(&body).context("OAuth token endpoint returned invalid JSON")?;
    Ok((status, value))
}

fn validate_oauth_token_value<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    if value.trim().is_empty() {
        bail!("OAuth response contains an empty {field}");
    }
    if value.len() > MAX_OAUTH_TOKEN_BYTES {
        bail!("OAuth response {field} exceeded the {MAX_OAUTH_TOKEN_BYTES}-byte limit");
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        bail!("OAuth response {field} contains whitespace or control characters");
    }
    Ok(value)
}

fn parse_oauth_scopes(value: Option<&serde_json::Value>, fallback: &str) -> Result<Vec<String>> {
    let value = match value {
        None | Some(serde_json::Value::Null) => fallback,
        Some(serde_json::Value::String(value)) => value,
        Some(_) => bail!("OAuth response has a non-string scope"),
    };
    if value.len() > MAX_OAUTH_SCOPES_BYTES {
        bail!("OAuth response scope exceeded the {MAX_OAUTH_SCOPES_BYTES}-byte limit");
    }
    if value
        .chars()
        .any(|character| character.is_control() && !character.is_whitespace())
    {
        bail!("OAuth response scope contains control characters");
    }
    Ok(value.split_whitespace().map(str::to_owned).collect())
}

fn expires_at_from_body(body: &serde_json::Value) -> Result<Option<u64>> {
    let Some(value) = body.get("expires_in") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let seconds = value
        .as_u64()
        .context("OAuth response has a non-numeric expires_in")?;
    if seconds > MAX_OAUTH_EXPIRES_IN_SECS {
        bail!("OAuth response expires_in exceeded the {MAX_OAUTH_EXPIRES_IN_SECS}-second limit");
    }
    Ok(expires_at_from_seconds(Some(seconds)))
}

fn stored_oauth_from_token_response(
    body: &serde_json::Value,
    previous_refresh_token: Option<&str>,
    fallback_scope: &str,
) -> Result<StoredOAuth> {
    let access_token = body
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .context("OAuth response is missing access_token")?;
    let access_token = validate_oauth_token_value(access_token, "access_token")?.to_owned();
    let refresh_token = match body.get("refresh_token") {
        None | Some(serde_json::Value::Null) => previous_refresh_token
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned),
        Some(serde_json::Value::String(value)) if value.trim().is_empty() => previous_refresh_token
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned),
        Some(serde_json::Value::String(value)) => {
            Some(validate_oauth_token_value(value, "refresh_token")?.to_owned())
        }
        Some(_) => bail!("OAuth response has a non-string refresh_token"),
    };
    Ok(StoredOAuth {
        access_token,
        refresh_token,
        expires_at: expires_at_from_body(body)?,
        scopes: parse_oauth_scopes(body.get("scope"), fallback_scope)?,
        subscription_type: None,
        rate_limit_tier: None,
        account: None,
    })
}

fn diagnostic_text(value: &str) -> String {
    let redacted = crate::error_log::redact_credentials(value);
    let text: String = redacted
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(512)
        .collect();
    let trimmed = text.trim();
    if trimmed.len() == text.len() {
        text
    } else {
        trimmed.to_owned()
    }
}

fn oauth_endpoint_error_message(body: &serde_json::Value, fallback: &str) -> String {
    body.get("error_description")
        .or_else(|| body.get("error"))
        .and_then(serde_json::Value::as_str)
        .map(diagnostic_text)
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// Outcome of a credential refresh attempt: the bearer token the transport
/// must put in the rebuilt request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefreshedCredential {
    pub access_token: String,
    /// Unix seconds, when the provider told us when it dies.
    pub expires_at: Option<u64>,
}

fn adoptable_credential(
    record: &StoredOAuth,
    failed_access_token: &str,
) -> Option<RefreshedCredential> {
    if record.access_token.trim().is_empty()
        || record.access_token == failed_access_token
        || oauth_expired(record.expires_at)
    {
        return None;
    }
    Some(RefreshedCredential {
        access_token: record.access_token.clone(),
        expires_at: record.expires_at,
    })
}

fn adoptable_candidate(
    candidates: &[LocatedOAuth],
    failed_access_token: &str,
) -> Option<RefreshedCredential> {
    let current = candidates.iter().find(|located| {
        (!located.provenance.is_upstream() || should_use_claude_ai_auth(&located.record.scopes))
            && !located.record.access_token.trim().is_empty()
            && (located.record.access_token == failed_access_token
                || !oauth_expired(located.record.expires_at))
    })?;
    adoptable_credential(&current.record, failed_access_token)
}

fn refreshable_candidate<'a>(
    candidates: &'a [LocatedOAuth],
    failed_access_token: &str,
) -> Option<&'a LocatedOAuth> {
    let refreshable = |located: &LocatedOAuth| {
        located
            .record
            .refresh_token
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            && should_use_claude_ai_auth(&located.record.scopes)
            && oauth_expired_with_buffer(located.record.expires_at)
    };
    if let Some(current) = candidates
        .iter()
        .find(|located| located.record.access_token == failed_access_token)
    {
        return refreshable(current).then_some(current);
    }
    candidates.iter().find(|located| refreshable(located))
}

fn candidate_with_provenance(
    candidates: &[LocatedOAuth],
    provenance: OAuthProvenance,
) -> Option<&LocatedOAuth> {
    candidates
        .iter()
        .find(|located| located.provenance == provenance)
}

/// Legacy `isOAuthTokenExpired` (`src/services/oauth/client.ts:344-353`): a
/// token counts as expired **5 minutes before** its stated expiry.
fn oauth_expired_with_buffer(expires_at: Option<u64>) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_secs());
    oauth_expired_with_buffer_at(expires_at, now)
}

fn oauth_expired_with_buffer_at(expires_at: Option<u64>, now: u64) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    now.saturating_add(OAUTH_EXPIRY_BUFFER_SECS) >= expires_at
}

/// Legacy `shouldUseClaudeAIAuth` (`src/services/oauth/client.ts:38-40`): the
/// refresh path is a Claude.ai-subscriber mechanism and requires the inference
/// scope. A token without it is never refreshed here.
fn should_use_claude_ai_auth(scopes: &[String]) -> bool {
    scopes
        .iter()
        .any(|scope| scope == CLAUDE_AI_INFERENCE_SCOPE)
}

/// Legacy `isClaudeAISubscriber` (`src/utils/auth.ts:1568-1574`) and
/// `isEnterpriseSubscriber` (`:1698-1700`) as a pure function of the stored
/// credential record plus the two cheap environment legs of
/// `isAnthropicAuthEnabled` (`:101-149`):
///
/// - `three_p` — Bedrock/Vertex/Foundry truthy: legacy returns false outright.
/// - `external_token` — `ANTHROPIC_AUTH_TOKEN` present: legacy disables
///   Anthropic auth for an externally-provided token (managed-context
///   exception not modelled; see the limit below).
///
/// The subscriber leg is scope-based exactly like legacy
/// (`shouldUseClaudeAIAuth(scopes)`); the enterprise leg reads
/// `subscriptionType` off the record, accepting the `account`-wrapped shape
/// `stored_account_tier` also accepts. **Recorded limit:** the full
/// `isAnthropicAuthEnabled` also consults settings (`apiKeyHelper`, settings
/// env keys) and bare mode, which this helper does not fold in — a stale
/// `oauth.json` beside an external API key can therefore over-report a
/// subscriber. Over-reporting only *reduces* retries (the subscriber gate
/// withholds `x-should-retry: true` and 429 retries), so the failure direction
/// is under-retrying, never a retry storm.
fn subscriber_flags_for(
    record: Option<&serde_json::Value>,
    three_p: bool,
    external_token: bool,
) -> (bool, bool) {
    if three_p || external_token {
        return (false, false);
    }
    let Some(record) = record else {
        return (false, false);
    };
    let account = record.get("account").unwrap_or(record);
    // Accept both the array form and a space-joined string (see
    // `config::deserialize_scopes`); a string record previously read as
    // "no scopes" and silently lost subscriber status.
    let scopes_value = record.get("scopes").or_else(|| account.get("scopes"));
    let scopes: Vec<String> = match scopes_value {
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(serde_json::Value::String(text)) => {
            text.split_whitespace().map(str::to_owned).collect()
        }
        _ => Vec::new(),
    };
    let subscriber = should_use_claude_ai_auth(&scopes);
    let enterprise = record
        .get("subscriptionType")
        .or_else(|| record.get("subscription_type"))
        .or_else(|| account.get("subscriptionType"))
        .or_else(|| account.get("subscription_type"))
        .and_then(serde_json::Value::as_str)
        == Some("enterprise");
    (subscriber, subscriber && enterprise)
}

/// [`subscriber_flags_for`] over the native or borrowed OAuth record in
/// `config_dir`.
/// A missing or corrupt record is `(false, false)` — legacy's answer for an
/// API-key session — never an error, so this is safe to call on every retry
/// decision without an IO failure path.
pub(crate) fn stored_subscriber_flags(config_dir: &Path) -> (bool, bool) {
    let three_p = [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| js_truthy_env(name).is_some());
    let external_token = std::env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|value| !value.is_empty());
    let record =
        usable_oauth_record(config_dir).and_then(|(record, _)| serde_json::to_value(record).ok());
    subscriber_flags_for(record.as_ref(), three_p, external_token)
}

/// [`stored_subscriber_flags`] over this process's config directory.
pub(crate) fn stored_subscriber_flags_from_process() -> (bool, bool) {
    match config_dir() {
        Ok(dir) => stored_subscriber_flags(&dir),
        Err(_) => (false, false),
    }
}

// ---------------------------------------------------------------------------
// SDK `initialize` account information
// ---------------------------------------------------------------------------

/// The `account` object of `SDKControlInitializeResponse` (`AccountInfoSchema`,
/// `src/entrypoints/sdk/coreSchemas.ts:1081-1097`).
///
/// Mirrors `getAccountInformation()` (`src/utils/auth.ts:1867-1910`) plus the
/// `apiProvider` key the response adds unconditionally (`print.ts:4479`).
/// Every field is optional: `None` is a field legacy leaves `undefined`, which
/// `JSON.stringify` drops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SdkAccountInformation {
    pub email: Option<String>,
    pub organization: Option<String>,
    /// `getSubscriptionName()` (`auth.ts:1718-1733`), not the raw tier.
    pub subscription_type: Option<String>,
    pub token_source: Option<String>,
    pub api_key_source: Option<String>,
    pub api_provider: Option<&'static str>,
}

/// `getAccountInformation()` (`src/utils/auth.ts:1867-1910`) as the SDK
/// `initialize` response reads it.
///
/// `provider` is `getAPIProvider()`: only [`ProviderKind::Anthropic`] is
/// legacy's `firstParty`; Bedrock and Vertex keep just the provider name
/// because the legacy function returns `undefined` there (`:1869-1872`). The
/// Rust-native OpenAI/Gemini providers have no legacy provider value (the
/// schema enum is firstParty/bedrock/vertex/foundry), so they report an empty
/// account rather than inventing one.
///
/// Recorded limits, all branches where this host has no observable source:
/// * `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR` / `CCR_OAUTH_TOKEN_FILE`
///   (`getAuthTokenSource`, `auth.ts:172-187`) are POSIX fd/carrier paths.
/// * The macOS keychain half of `/login managed key` is unported (same note on
///   [`anthropic_api_key_with_source`]).
/// * `getOauthAccountInfo()` reads legacy's global config; the Rust store is
///   `oauth.json`'s `account` envelope, which is the record this CLI writes at
///   login.
pub fn sdk_account_information(
    provider: crate::api::ProviderKind,
    bare: bool,
    prefer_third_party: bool,
    paths: &crate::config::SettingsPaths,
) -> Result<SdkAccountInformation> {
    use crate::provider_types::ProviderKind;

    let api_provider = match provider {
        ProviderKind::Anthropic => Some("firstParty"),
        ProviderKind::Bedrock => Some("bedrock"),
        ProviderKind::Vertex => Some("vertex"),
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses | ProviderKind::Gemini => None,
    };
    let mut info = SdkAccountInformation {
        api_provider,
        ..Default::default()
    };
    if provider != ProviderKind::Anthropic {
        return Ok(info);
    }

    let config_dir = paths.codeness_home.clone();
    let api_key = anthropic_api_key_with_source(bare, prefer_third_party, paths)?;
    if api_key.key.is_some() {
        info.api_key_source = Some(api_key.source.to_owned());
    }

    let token_source = auth_token_source(bare, paths, &config_dir);
    if matches!(
        token_source.as_str(),
        "CLAUDE_CODE_OAUTH_TOKEN" | "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"
    ) {
        info.token_source = Some(token_source.clone());
    } else {
        // `isClaudeAISubscriber()` (`auth.ts:1568-1574`). The stored record is
        // read directly rather than through `stored_subscriber_flags`: that
        // helper looks for `scopes` under `account` when an `account` envelope
        // exists, while this CLI serializes `scopes` at the top level.
        let stored = read_stored_oauth(&config_dir).ok();
        if stored_claude_ai_subscriber(stored.as_ref(), bare, paths) {
            info.subscription_type = Some(subscription_name(
                stored
                    .as_ref()
                    .and_then(|record| record.subscription_type.as_deref()),
            ));
        } else {
            info.token_source = Some(token_source.clone());
        }
    }

    // `auth.ts:1890-1908`: organization and email come from the OAuth account
    // envelope, and only on a claude.ai login or the `/login managed key`.
    if token_source == "claude.ai" || info.api_key_source.as_deref() == Some("/login managed key") {
        if let Some(account) = read_stored_oauth(&config_dir)
            .ok()
            .and_then(|record| record.account.clone())
        {
            info.organization = account.organization_name.filter(|value| !value.is_empty());
            info.email = Some(account.email_address).filter(|value| !value.is_empty());
        }
    }
    Ok(info)
}

/// `getSubscriptionName()` (`src/utils/auth.ts:1718-1733`).
fn subscription_name(subscription_type: Option<&str>) -> String {
    match subscription_type {
        Some("enterprise") => "Claude Enterprise",
        Some("team") => "Claude Team",
        Some("max") => "Claude Max",
        Some("pro") => "Claude Pro",
        _ => "Claude API",
    }
    .to_owned()
}

/// `getAuthTokenSource()` (`src/utils/auth.ts:154-208`) for the branches this
/// host can observe. The fd/carrier-token arms are absent (documented on
/// [`sdk_account_information`]); every other arm keeps legacy's order.
fn auth_token_source(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    config_dir: &Path,
) -> String {
    let managed = is_managed_oauth_context();
    let helper = |bare: bool| {
        configured_api_key_helper(
            bare,
            paths,
            &crate::config::enabled_setting_sources(),
            &crate::config::PolicySources::default(),
        )
        .is_some()
    };
    if bare {
        return if helper(true) { "apiKeyHelper" } else { "none" }.to_owned();
    }
    if js_truthy_env("ANTHROPIC_AUTH_TOKEN").is_some() && !managed {
        return "ANTHROPIC_AUTH_TOKEN".to_owned();
    }
    if js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
        return "CLAUDE_CODE_OAUTH_TOKEN".to_owned();
    }
    if helper(false) && !managed {
        return "apiKeyHelper".to_owned();
    }
    // `getAuthTokenSource`'s claude.ai arm (`auth.ts:201-204`) checks only
    // `shouldUseClaudeAIAuth(scopes)` plus an access token; the
    // `isAnthropicAuthEnabled` gates belong to `isClaudeAISubscriber` and are
    // applied by [`stored_claude_ai_subscriber`] instead. The record may live
    // in this CLI's `oauth.json` or in an existing Claude Code sign-in. Native
    // OAuth is not URL-gated; only the upstream sign-in is withheld from a
    // custom or empty base URL.
    if stored_claude_ai_token(
        request_usable_oauth_record(config_dir)
            .map(|(record, _)| record)
            .as_ref(),
    ) {
        return "claude.ai".to_owned();
    }
    "none".to_owned()
}

/// Legacy's `INVALID_API_KEY_ERROR_MESSAGE` (`src/services/api/errors.ts:156`),
/// rendered as an assistant line (`⎿`) when a turn has no usable credential.
/// Byte-identical to legacy, including the U+00B7 middle dot and both spaces.
pub const NOT_LOGGED_IN_MESSAGE: &str = "Not logged in · Please run /login";

/// Does this session carry a credential that legacy's turn path accepts?
///
/// This is the gate the turn start consults BEFORE building a request. It
/// answers legacy's `isAnthropicAuthEnabled` / `getAuthTokenSource` /
/// `getAnthropicApiKeyWithSource` composition, with one deliberate `CodeNess`
/// extension: the two credential names this port documents for its own users
/// — `CODENESS_API_KEY` and `ANTHROPIC_API_KEY` — count as authentication.
/// The legacy audit refused them because the fork it was compared against read
/// only the product-specific API key; for a standalone `CodeNess` install, a user who exported
/// one of those keys must not be told "Not logged in" after the TUI painted
/// "Ready".
///
/// Accepted, in legacy's order:
/// 1. a custom-provider credential (`custom_provider`): the active provider
///    profile supplies the key that `Settings` already resolved — legacy's
///    custom-endpoint key analogue;
/// 2. any [`auth_token_source`] other than `none`: `ANTHROPIC_AUTH_TOKEN`,
///    `CLAUDE_CODE_OAUTH_TOKEN`, or a stored Claude.ai OAuth record
///    (`auth.ts:160-206`) from this CLI's `oauth.json` or an existing Claude
///    Code sign-in;
/// 3. any [`anthropic_api_key_with_source`] other than `none`: an approved
///    `CODENESS_API_KEY`/stored key, print mode's `preferThirdPartyAuthentication`
///    key, a configured `apiKeyHelper`, or the `/login` managed key
///    (`auth.ts:227-352`);
/// 4. a non-empty `CODENESS_API_KEY` or `ANTHROPIC_API_KEY` (see above).
///
/// A bare `OPENAI_API_KEY`/`GEMINI_API_KEY` is not accepted here: it only
/// belongs to a route the caller selected, and that route already resolves the
/// key into the live client (`turn_credentials_present` checks it first).
pub fn turn_has_credential(
    bare: bool,
    prefer_third_party: bool,
    paths: &crate::config::SettingsPaths,
    config_dir: &Path,
    custom_provider: bool,
) -> bool {
    if custom_provider {
        return true;
    }
    if auth_token_source(bare, paths, config_dir) != "none" {
        return true;
    }
    if anthropic_api_key_with_source(bare, prefer_third_party, paths)
        .is_ok_and(|resolved| resolved.source != "none")
    {
        return true;
    }
    !bare
        && ["CODENESS_API_KEY", "ANTHROPIC_API_KEY"]
            .iter()
            .any(|name| js_truthy_env(name).is_some())
}

/// `getClaudeAIOAuthTokens()`'s subscriber leg: a stored access token carrying
/// the Claude.ai inference scope (`shouldUseClaudeAIAuth`,
/// `src/services/oauth/client.ts:38-40`).
fn stored_claude_ai_token(record: Option<&StoredOAuth>) -> bool {
    record.is_some_and(|record| {
        !record.access_token.trim().is_empty() && should_use_claude_ai_auth(&record.scopes)
    })
}

/// `isClaudeAISubscriber()` (`src/utils/auth.ts:1568-1574`) =
/// `isAnthropicAuthEnabled()` && `shouldUseClaudeAIAuth(scopes)` for the stored
/// record.
///
/// [`stored_subscriber_flags`] cannot answer this from a Rust-native
/// `oauth.json`: it reads `scopes`/`subscriptionType` under the `account`
/// envelope when one is present, while [`StoredOAuth`] serializes `scopes` at
/// the top level and keeps the envelope for display metadata only.
///
/// The env/settings legs of `isAnthropicAuthEnabled` (`auth.ts:101-149`) this
/// host can observe are folded here, including the managed-context exemptions.
fn stored_claude_ai_subscriber(
    record: Option<&StoredOAuth>,
    bare: bool,
    paths: &crate::config::SettingsPaths,
) -> bool {
    if bare {
        return false;
    }
    if js_truthy_env("ANTHROPIC_UNIX_SOCKET").is_some() {
        return js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN").is_some();
    }
    let managed = is_managed_oauth_context();
    let three_p = [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| crate::config::env_truthy(name));
    let helper = configured_api_key_helper(
        false,
        paths,
        &crate::config::enabled_setting_sources(),
        &crate::config::PolicySources::default(),
    )
    .is_some();
    let external_token = (js_truthy_env("ANTHROPIC_AUTH_TOKEN").is_some()
        || js_truthy_env("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR").is_some()
        || helper)
        && !managed;
    let external_api_key = js_truthy_env("CODENESS_API_KEY").is_some() && !managed;
    !three_p && !external_token && !external_api_key && stored_claude_ai_token(record)
}

/// `isManagedOAuthContext()` (`src/utils/auth.ts:92-98`).
fn is_managed_oauth_context() -> bool {
    js_truthy_env("CLAUDE_CODE_REMOTE").is_some()
        || env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref() == Some("claude-desktop")
}

/// Cross-process lock file held for the OAuth exchange + persist window only.
/// Beside `oauth.json`, so two processes sharing a config dir serialize the
/// refresh without a config-home-wide lock.
const REFRESH_LOCK_FILE: &str = "oauth.refresh.lock";
/// The exchange already bounds itself to 15 s; waiting a little longer than
/// that lets a healthy peer finish, while a wedged holder does not hang this
/// process forever. Falling through unsynchronized is safe because the CAS
/// re-read still refuses to overwrite a token another process wrote.
const REFRESH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const REFRESH_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// RAII holder for the cross-process refresh lock. The OS releases the lock
/// when the file handle closes, so a crash cannot leave a stale lock behind.
struct RefreshFileLock {
    file: fs::File,
}

impl Drop for RefreshFileLock {
    fn drop(&mut self) {
        // The standard library's file lock is released on close anyway; the
        // explicit unlock just makes the critical-section end obvious.
        let _ = self.file.unlock();
    }
}

/// Acquire `REFRESH_LOCK_FILE` in `config_dir`, waiting up to `wait`.
///
/// Returns `None` when the lock cannot be opened or locked (permissions, an
/// unsupported filesystem) or when the wait expires. The caller then proceeds
/// exactly as it did before the lock existed: the compare-and-set re-read is
/// the correctness backstop, and a failed refresh must not be turned into a
/// hard error just because advisory locking is unavailable.
fn acquire_refresh_file_lock(
    config_dir: &Path,
    wait: std::time::Duration,
) -> Option<RefreshFileLock> {
    let path = config_dir.join(REFRESH_LOCK_FILE);
    let _ = fs::create_dir_all(config_dir);
    let file = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "codeness: could not open the OAuth refresh lock {}: {error}; continuing without it",
                path.display()
            );
            return None;
        }
    };
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(RefreshFileLock { file }),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(REFRESH_LOCK_POLL);
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                eprintln!(
                    "codeness: timed out waiting for the OAuth refresh lock {}; continuing without it",
                    path.display()
                );
                return None;
            }
            Err(std::fs::TryLockError::Error(error)) => {
                eprintln!(
                    "codeness: could not lock the OAuth refresh lock {}: {error}; continuing without it",
                    path.display()
                );
                return None;
            }
        }
    }
}

/// In-process single-flight for operations that must serialize with OAuth
/// refreshes, including logout. Weak entries avoid pinning one mutex per config
/// directory in a long-lived process.
fn oauth_refresh_flight_lock(config_dir: &Path) -> std::sync::Arc<Mutex<()>> {
    static REFRESH_FLIGHTS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let registry = REFRESH_FLIGHTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut flights = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = flights.get(config_dir).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let flight = std::sync::Arc::new(Mutex::new(()));
    flights.insert(config_dir.to_path_buf(), std::sync::Arc::downgrade(&flight));
    flight
}

/// Refresh the stored Rust OAuth credential after the provider rejected it.
///
/// This is the port of legacy `handleOAuth401Error`
/// (`src/utils/auth.ts:1364-1396`) onto `checkAndRefreshOAuthTokenIfNeeded`
/// force mode (`:1451-1566`), with the token exchange itself from
/// `refreshOAuthToken` (`src/services/oauth/client.ts:146-206`). The order of
/// checks is legacy's, and each early return matches legacy's `return false`
/// (meaning: "no fresh credential, report the auth failure"):
///
/// 1. Nothing stored (`ENOENT`, or an env-var/API-key session that never wrote
///    `oauth.json`) → `None`. Legacy returns false at `:1384-1386` because
///    there is no refresh token.
/// 2. Storage holds a *different* access token than the one that failed →
///    another process already refreshed; adopt it without a second exchange
///    (legacy `:1388-1392`, `tengu_oauth_401_recovered_from_keychain`).
/// 3. Same token, but no refresh token, or the scopes are not Claude.ai
///    inference scopes → `None` (legacy `:1468-1474`).
/// 4. Same token and local clock says it still has more than the 5-minute
///    buffer left → `None`. Legacy keeps this check even in force mode
///    (`:1476-1486`): the re-read after clearing the caches gates the actual
///    exchange, so a server-side rejection of a locally-fresh token does not
///    burn a refresh.
/// 5. Otherwise exchange the refresh token and persist the result
///    (`:1534-1548`). A failed exchange re-reads storage first, so a race with
///    another process still yields a usable credential
///    (`:1549-1560`, `tengu_oauth_token_refresh_race_recovered`).
///
/// Legacy takes a cross-process lockfile over the config dir (`:1488-1520`)
/// because several CC processes refresh concurrently. This port takes a
/// cross-process lock file beside `oauth.json` for the exchange + persist
/// window only (see [`acquire_refresh_file_lock`]), on top of an in-process
/// single-flight keyed by the config dir: concurrent callers in one process
/// queue on a shared mutex, re-read `oauth.json` after acquiring it, adopt a
/// token another caller just wrote, and otherwise perform exactly one exchange.
/// The pre-exchange re-read and the token writes are the only work under the
/// file lock; the fast paths above, the post-exchange profile/role enrichment
/// and the failure-recovery read stay outside it. A failed lock acquisition
/// degrades to the previous behaviour rather than failing the refresh, and the
/// compare-and-set re-read under the file lock still refuses to overwrite a
/// token another process wrote. The in-flight dedup legacy does per failed
/// token (`:1342-1375`) lives in `api::ApiClient`, which refreshes at most once
/// per request run.
pub fn refresh_stored_oauth(
    config_dir: &Path,
    failed_access_token: &str,
) -> Result<Option<RefreshedCredential>> {
    refresh_stored_oauth_with_wait(config_dir, failed_access_token, REFRESH_LOCK_WAIT)
}

/// [`refresh_stored_oauth`] with an explicit cross-process lock wait. The
/// production entry point always uses [`REFRESH_LOCK_WAIT`]; the parameter
/// exists so tests can exercise the timeout degradation without stalling for
/// the 20 s production budget.
fn refresh_stored_oauth_with_wait(
    config_dir: &Path,
    failed_access_token: &str,
    lock_wait: std::time::Duration,
) -> Result<Option<RefreshedCredential>> {
    let candidates = oauth_candidates(config_dir);
    if let Some(credential) = adoptable_candidate(&candidates, failed_access_token) {
        return Ok(Some(credential));
    }

    // The source is re-read under each lock; here its presence, freshness, and
    // inference scopes decide whether a network exchange is even possible.
    if refreshable_candidate(&candidates, failed_access_token).is_none() {
        return Ok(None);
    }

    // Everything below may hit the network, so collapse concurrent callers for
    // this store. The fast path above is lock-free: a token somebody already
    // refreshed is adopted without ever contending.
    let flight = oauth_refresh_flight_lock(config_dir);
    let _flight_guard = flight
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Second read under the in-process flight lock. While this call waited, a
    // caller in this process may have completed the exchange; adopt that token
    // rather than posting again.
    let candidates = oauth_candidates(config_dir);
    if let Some(credential) = adoptable_candidate(&candidates, failed_access_token) {
        return Ok(Some(credential));
    }

    // Cross-process critical section. Another process may have refreshed the
    // same store while this call was waiting for the in-process flight, so the
    // token and the local gates are re-read *inside* the file lock. Only the
    // re-read, the exchange and the persist run under it; the early returns
    // above and the failure recovery below do not.
    let process_lock = acquire_refresh_file_lock(config_dir, lock_wait);
    let candidates = oauth_candidates(config_dir);
    if let Some(credential) = adoptable_candidate(&candidates, failed_access_token) {
        return Ok(Some(credential));
    }
    let Some(candidate) = refreshable_candidate(&candidates, failed_access_token) else {
        return Ok(None);
    };
    let stored = candidate.record.clone();
    let provenance = candidate.provenance;
    let Some(refresh_token) = stored
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };

    let outcome = match request_token_refresh(refresh_token, &stored.scopes) {
        Ok(fresh) => {
            let mut fresh = fresh;
            fresh.account.clone_from(&stored.account);
            fresh
                .subscription_type
                .clone_from(&stored.subscription_type);
            fresh.rate_limit_tier.clone_from(&stored.rate_limit_tier);

            // Compare-and-set before writing. The exchange above is slow enough
            // for another process to have stored a newer token; that token is
            // neither the one this call failed on nor the one just minted, so it
            // wins and this stale response is discarded instead of overwriting
            // it.
            let current_candidates = oauth_candidates(config_dir);
            if let Some(current) = candidate_with_provenance(&current_candidates, provenance)
                && current.record.access_token != fresh.access_token
                && (!current.provenance.is_upstream()
                    || should_use_claude_ai_auth(&current.record.scopes))
                && let Some(credential) = adoptable_credential(&current.record, failed_access_token)
            {
                return Ok(Some(credential));
            }
            // Persist to the SAME directory this call read: `persist_oauth`
            // resolves the process-wide config dir, which would write a
            // refreshed token to a different store when the caller supplied an
            // explicit one.
            //
            // Persist the bare token immediately, still inside the lock: a
            // process waiting for this lock can then adopt it, and a failure in
            // the later enrichment step cannot lose it. A failed write must not
            // discard the token either: it is still valid for this process, and
            // the enriched write below is a second chance.
            let token_persisted = match persist_account_info(config_dir, &fresh) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!(
                        "codeness: could not persist the refreshed OAuth credential: {error:#}; \
                         continuing with the in-memory token"
                    );
                    false
                }
            };
            Ok((fresh, token_persisted))
        }
        Err(error) => Err(error),
    };
    // Release the cross-process lock before enrichment and the recovery read:
    // the exchange+persist window is the only span another process must
    // serialize against.
    drop(process_lock);
    match outcome {
        Ok((fresh, token_persisted)) => {
            // Profile/role enrichment performs network I/O (up to two requests),
            // so it stays outside the cross-process critical section. It is
            // best-effort: an error must not throw away the token just minted.
            let before_enrichment = fresh.clone();
            let fresh = match attach_profile_and_roles(&fresh, None) {
                Ok(fresh) => fresh,
                Err(error) => {
                    eprintln!(
                        "codeness: could not enrich the refreshed OAuth credential: {error:#}; \
                         continuing with the token"
                    );
                    fresh
                }
            };
            let enrichment_changed = fresh.subscription_type != before_enrichment.subscription_type
                || fresh.rate_limit_tier != before_enrichment.rate_limit_tier
                || fresh.account != before_enrichment.account;
            // A second write is only needed when enrichment changed the record,
            // or when the first write failed and this is the retry. The common
            // case (already-complete stored metadata) therefore keeps the
            // original single-write cost.
            if enrichment_changed || !token_persisted {
                // Persist the enriched record under the same lock, but only if
                // storage still holds this token (or no newer token has
                // appeared). This keeps the compare-and-set and the write
                // atomic for other refreshers without holding the lock across
                // the network calls above.
                if let Some(credential) = persist_oauth_enrichment_if_current(
                    config_dir,
                    &before_enrichment,
                    &fresh,
                    failed_access_token,
                    lock_wait,
                )? {
                    return Ok(Some(credential));
                }
            }
            Ok(Some(RefreshedCredential {
                access_token: fresh.access_token.clone(),
                expires_at: fresh.expires_at,
            }))
        }
        Err(error) => {
            // Legacy does not give up on the exchange error: it re-reads
            // storage, because a concurrent process may have completed a
            // refresh in the meantime (`src/utils/auth.ts:1549-1560`).
            let candidates = oauth_candidates(config_dir);
            if let Some(credential) = adoptable_candidate(&candidates, failed_access_token) {
                return Ok(Some(credential));
            }
            // Nothing recoverable. The provider's own 401/403 is the real
            // failure (legacy logs this and returns false), so it is reported
            // by the caller rather than thrown from here.
            eprintln!(
                "codeness: OAuth token refresh failed: {}",
                crate::error_log::redact_credentials(&format!("{error:#}"))
            );
            Ok(None)
        }
    }
}

/// One `grant_type=refresh_token` exchange. Legacy posts
/// `{grant_type, refresh_token, client_id, scope}` to `TOKEN_URL` with a 15 s
/// timeout (`src/services/oauth/client.ts:150-173`) and treats a non-200 as a
/// failed refresh.
fn request_token_refresh(refresh_token: &str, scopes: &[String]) -> Result<StoredOAuth> {
    // Legacy omits the requested scopes for Claude.ai tokens so the default
    // CLAUDE_AI_OAUTH_SCOPES apply, which lets a refresh pick up newly granted
    // scopes without a re-login (`src/utils/auth.ts:1535-1542`).
    let scope = if should_use_claude_ai_auth(scopes) {
        CLAUDE_AI_OAUTH_SCOPES.join(" ")
    } else {
        scopes.join(" ")
    };
    // Shared with the two login paths rather than re-reading the variable here:
    // this is the leg that PUTS A REFRESH TOKEN IN THE REQUEST BODY, so it is the
    // one the allowlist exists to gate, and an inline `env::var` copy of the
    // default silently exempted it from both the gate and the custom-base rewrite.
    // One behaviour change falls out, on purpose: a whitespace-only
    // `CLAUDE_CODE_OAUTH_TOKEN_URL` now means "use the default" as it does at the
    // other two sites, where previously this site passed it to
    // `validate_oauth_endpoint` and failed the refresh.
    let body = request_refresh_token_body(refresh_token, &scope)?;
    // Legacy keeps the old refresh token when the response omits one
    // (`src/services/oauth/client.ts:178`).
    stored_oauth_from_token_response(&body, Some(refresh_token), &scope)
}

fn is_safe_env_name(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
        })
}

fn non_empty_env(name: &str) -> bool {
    env::var_os(name)
        .is_some_and(|value| !value.is_empty() && !value.to_string_lossy().trim().is_empty())
}

/// JavaScript truthiness for an environment variable: legacy's
/// `getAnthropicApiKeyWithSource` gates every env read on the bare
/// `if (process.env.X)` form (`src/utils/auth.ts:237,253-255,279-301`), where
/// any non-empty string — including whitespace — is truthy. `non_empty_env`
/// (the trim-based Rust idiom) is *stricter*, so the provenance port uses this
/// one instead to stay faithful.
fn js_truthy_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Legacy `normalizeApiKeyForConfig` (`src/utils/authPortable.ts:17-19`):
/// `apiKey.slice(-20)`. JS slices UTF-16 code units; Anthropic API keys are
/// ASCII, so a char-based suffix is equivalent for every realistic input.
fn normalize_api_key_for_config(api_key: &str) -> String {
    let tail: Vec<char> = api_key.chars().rev().take(20).collect();
    tail.into_iter().rev().collect()
}

/// A legacy approval string of at most 20 characters could be either a whole
/// short credential or the suffix of a longer one. The lookup remains
/// compatible with stored entries; writes remove an exact short credential
/// instead of adding it. Do not change the public status helper's suffix
/// semantics without migrating all existing configuration files.
fn is_short_legacy_api_key_approval(api_key: &str) -> bool {
    api_key.chars().count() <= 20
}

/// `AwsCredentials` (`src/utils/aws.ts:5`) — the shape
/// `aws sts get-session-token` / `assume-role` returns.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AwsCredentials")
            .field("access_key_id", &redacted_presence(&self.access_key_id))
            .field(
                "secret_access_key",
                &redacted_presence(&self.secret_access_key),
            )
            .field("session_token", &redacted_presence(&self.session_token))
            .field("expiration", &self.expiration)
            .finish()
    }
}

/// `AwsStsOutput` (`aws.ts:13`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AwsStsOutput {
    pub credentials: AwsCredentials,
}

/// `isAwsCredentialsProviderError` (`aws.ts:21`). Legacy inspects `err.name`;
/// the Rust twin takes that name because no AWS SDK error type lives here.
pub(crate) fn is_aws_credentials_provider_error(error_name: &str) -> bool {
    error_name == "CredentialsProviderError"
}

/// `isValidAwsStsOutput` (`aws.ts:26`): `Credentials` must be an object with
/// three non-empty strings. `Expiration` is not checked, exactly as legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn is_valid_aws_sts_output(value: &serde_json::Value) -> bool {
    let Some(credentials) = value
        .as_object()
        .and_then(|output| output.get("Credentials"))
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    ["AccessKeyId", "SecretAccessKey", "SessionToken"]
        .iter()
        .all(|field| {
            credentials
                .get(*field)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| !text.is_empty())
        })
}

/// `AwsAuthStatus` (`src/utils/awsAuthStatusManager.ts:12`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AwsAuthStatus {
    pub is_authenticating: bool,
    pub output: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `AwsAuthStatusManager` (`awsAuthStatusManager.ts:18`): the
/// provider-agnostic auth-refresh state the SDK's `auth_status` message and
/// the UI both read. Legacy adds a change signal; this CLI has no in-process
/// subscriber surface, so callers poll [`Self::get_status`] instead.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AwsAuthStatusManager {
    status: AwsAuthStatus,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AwsAuthStatusManager {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_status(&self) -> AwsAuthStatus {
        self.status.clone()
    }

    pub fn start_authentication(&mut self) {
        self.status = AwsAuthStatus {
            is_authenticating: true,
            output: Vec::new(),
            error: None,
        };
    }

    pub fn add_output(&mut self, line: impl Into<String>) {
        self.status.output.push(line.into());
    }

    pub fn set_error(&mut self, error: impl Into<String>) {
        self.status.error = Some(error.into());
    }

    pub fn end_authentication(&mut self, success: bool) {
        if success {
            self.status = AwsAuthStatus::default();
        } else {
            self.status.is_authenticating = false;
        }
    }
}

/// Legacy `isValidApiKey` (`src/utils/auth.ts:1094-1097`):
/// `/^[a-zA-Z0-9-_]+$/`. That character class's `9-_` is a *range*
/// (0x39..=0x5f), so it also admits `:;<=>?@[\]^`. Reproduced literally: a key
/// legacy accepts must not be rejected by this port, or a login that legacy
/// completes would fail here.
fn is_valid_api_key(api_key: &str) -> bool {
    !api_key.is_empty()
        && api_key.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || character == '-'
                || character == '_'
                || matches!(character, ':'..='@' | '['..=']' | '^')
        })
}

/// Save the managed Console key as a current-user DPAPI envelope. Its legacy
/// approval suffix remains in the ordinary config only when the key is longer
/// than 20 ASCII characters; for shorter keys, that suffix would disclose the
/// entire credential, so the raw matching approval is removed instead.
fn store_primary_api_key(api_key: &str, paths: &crate::config::SettingsPaths) -> Result<()> {
    if !is_valid_api_key(api_key) {
        bail!(
            "Invalid API key format. API key must contain only alphanumeric characters, dashes, and underscores."
        );
    }
    let protected = credential_document::encode_managed_key(api_key)?;
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.backup_dir();
    crate::config::update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        let object = config
            .as_object_mut()
            .context("global config is not a JSON object")?;
        if let Some(mut previous) = object.insert("primaryApiKey".to_owned(), protected) {
            credential_document::zeroize_json_value(&mut previous);
        }
        let normalized = normalize_api_key_for_config(api_key);
        let responses = object
            .entry("customApiKeyResponses")
            .or_insert_with(|| serde_json::json!({ "approved": [], "rejected": [] }));
        let responses = responses
            .as_object_mut()
            .context("customApiKeyResponses is not a JSON object")?;
        let approved = responses
            .entry("approved")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        let approved = approved
            .as_array_mut()
            .context("customApiKeyResponses.approved is not a JSON array")?;
        if !is_short_legacy_api_key_approval(api_key) {
            if !approved
                .iter()
                .any(|value| value.as_str() == Some(normalized.as_str()))
            {
                approved.push(serde_json::Value::String(normalized));
            }
        } else {
            // The old suffix is the whole key at <=20 characters. Drop the
            // exact legacy value instead of persisting the credential.
            approved.retain(|value| value.as_str() != Some(normalized.as_str()));
        }
        responses
            .entry("rejected")
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        credential_document::remove_raw_key_approvals(config, api_key);
        Ok(())
    })
    .with_context(|| format!("could not persist the API key to {}", file.display()))?;
    warn_unsanitized_managed_key_backups(paths);
    Ok(())
}

fn migrate_plaintext_managed_key(
    api_key: &str,
    paths: &crate::config::SettingsPaths,
) -> Result<()> {
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.backup_dir();
    crate::config::update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        // Do not overwrite a concurrent login or logout with the old snapshot.
        if config
            .get("primaryApiKey")
            .and_then(serde_json::Value::as_str)
            == Some(api_key)
        {
            *config = credential_document::protect_global_config(config)?;
        }
        Ok(())
    })?;
    warn_unsanitized_managed_key_backups(paths);
    Ok(())
}

fn clear_managed_api_key(paths: &crate::config::SettingsPaths) -> Result<bool> {
    let file = paths.legacy_global_config_file();
    if !file.is_file() {
        return Ok(false);
    }
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.backup_dir();
    let removed =
        crate::config::update_global_config(&file, &defaults, Some(&backup_dir), |config| {
            credential_document::remove_managed_key(config)
        })?;
    warn_unsanitized_managed_key_backups(paths);
    Ok(removed)
}

/// Legacy `fileSuffixForOauthConfig` (`src/constants/oauth.ts:18-31`) with
/// `getOauthConfigType` (`:6-16`) inlined. Only consulted when
/// `CLAUDE_CONFIG_DIR` is set, exactly as `getGlobalClaudeFile` does
/// (`src/utils/env.ts:28-33`).
///
/// `pub(crate)` because the ONE global-config resolver now lives on
/// [`crate::config::SettingsPaths::legacy_global_config_file`]; it calls this
/// rather than carrying a second copy of the suffix ladder. The tests for the
/// suffix stay here, beside it.
pub(crate) fn oauth_config_file_suffix() -> &'static str {
    if js_truthy_env("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_some() {
        return "-custom-oauth";
    }
    if env::var("USER_TYPE").is_ok_and(|value| value == "ant") {
        if crate::config::env_truthy("USE_LOCAL_OAUTH") {
            return "-local-oauth";
        }
        if crate::config::env_truthy("USE_STAGING_OAUTH") {
            return "-staging-oauth";
        }
    }
    ""
}

// Legacy `getGlobalClaudeFile` (`src/utils/env.ts:18-34`) lives in exactly one
// place — [`crate::config::SettingsPaths::legacy_global_config_file`]. This
// module used to carry its own faithful copy while `config.rs` carried a
// simplified `.claude.json`-only one, and six production call sites read the
// simplified one: a split-brain where the same user's approval lived in
// `.config.json` (or `.claude-local-oauth.json`) and the reader looked at
// `.claude.json`. The ladder was collapsed into the settings-path type so the
// suffix helper here and the resolver there cannot drift apart. `oauth_config_file_suffix`
// above is the piece `config.rs` calls back into.

fn read_json_file(path: &Path) -> Option<serde_json::Value> {
    let contents = crate::config::read_public_config_bytes(path).ok()??;
    serde_json::from_slice(&contents).ok()
}

#[cfg(test)]
mod global_config_bounded_read_tests {
    use super::read_json_file;
    use std::fs;

    #[test]
    fn global_config_reader_preserves_json_and_rejects_sparse_oversized_files() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join(".claude.json");
        fs::write(&path, br#"{"primaryApiKey":"synthetic-key"}"#)
            .expect("write valid global config");
        assert_eq!(
            read_json_file(&path),
            Some(serde_json::json!({"primaryApiKey": "synthetic-key"}))
        );

        let sparse = fs::File::create(&path).expect("create sparse global config");
        sparse
            .set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("extend sparse global config");
        assert!(read_json_file(&path).is_none());
    }
}

/// `readCustomApiStorage().apiKey` (`src/utils/customApiStorage.ts:38-81`) is
/// backed by `{legacy_home}/.credentials.json` under `customApiEndpoint` — either the
/// providers-shaped object (current id match, else the first valid entry) or the
/// old single-endpoint shape. An empty-string stored key is JS-falsy in
/// `apiKeyEnv || persistedCustomApiKey` (`auth.ts:258`), so it maps to `None`.
/// Both the legacy plaintext form and the current DPAPI envelope are decoded
/// through the same bounded reader as provider CRUD.
fn custom_api_key_from_store(legacy_home: &Path) -> Option<String> {
    const MAX_PROVIDER_CREDENTIAL_FILE_BYTES: u64 = 1024 * 1024;
    let path = legacy_home.join(".credentials.json");
    let bytes = read_private_credential_file_zeroizing(
        &path,
        MAX_PROVIDER_CREDENTIAL_FILE_BYTES,
        "custom provider credentials",
        "run 'codeness auth login' again",
    )
    .ok()?;
    let data = serde_json::from_slice(&bytes).ok()?;
    // One implementation for the two-store reader: the pure port owns the
    // providers-vs-single-endpoint selection (`customApiStorage.ts:38-81`),
    // including that a providers-shaped list is read through the NORMALIZED
    // entries (trimmed ids, non-object items dropped) and the JS-object
    // guards. The old inline copy of this decision diverged on those edges;
    // collapsing it is the same "one predicate, no looser copy" fix applied
    // to the PowerShell read-only gate in round 26.
    let storage = crate::custom_api_storage::read_custom_api_storage(&data);
    storage
        .get("apiKey")
        .and_then(serde_json::Value::as_str)
        // Empty-string stored key is JS-falsy in `apiKeyEnv ||
        // readCustomApiStorage().apiKey` (`auth.ts:258`) -> None.
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// `apiKeyHelper` execution + TTL cache
// (`src/utils/auth.ts:82`, `:354-381`, `:434-607`)
// ---------------------------------------------------------------------------
//
// Legacy does not merely *report* an `apiKeyHelper`: it runs the configured
// shell command, trims stdout, and uses that as the API key
// (`auth.ts:562-577`), cached for `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`
// (default 5 min, `auth.ts:82`, `:439-454`). Until this section the Rust port
// had no such thing — `auth.rs` said so outright ("a cache this tree never
// populates (no helper subprocess execution exists in Rust)"), and
// `api.rs:1767` repeated it. This is the executor half only.
//
// ## Trust is NOT decided here — by design
//
// Legacy refuses to run a project-/local-settings helper before the workspace
// trust dialog (`auth.ts:550-560`, mirrored by `prefetchApiKeyFromApiKeyHelperIfSafe`
// at `:595-607`). That enforcement belongs to another lane, so it is a
// parameter here: [`ApiKeyHelperGate::may_execute`] is consulted immediately
// before the spawn and, if it says no, nothing is executed and `None` is
// returned exactly like legacy's `return null`. The default
// [`AllowAllHelperExecution`] adds no policy of its own — it exists so this
// module can be used before a gate is wired, not to stand in for one. A gate
// implementation needs only the *provenance* the port already computes
// ([`configured_api_key_helper_provenance`]), never the cache internals.
//
// ## It must not become a Codeness credential source
//
// The ratified contract is that explicit provider routes never borrow a
// stored Codeness credential (`config.rs:830 codeness_api_key`). Reading that rule
// the other way — a helper output flowing into provider resolution — would
// silently reverse it, so this executor is reachable ONLY from
// [`anthropic_api_key_with_source`] (legacy's Anthropic provenance path,
// `auth.ts:324-341`) and from callers a gate wraps. Nothing in
// `SettingsResolver` reads this cache; `config.rs` has a test pinning that.
//
// ## Recorded divergences (never invented around)
//
// - SWR refresh is *blocking* here. Legacy returns the stale value at once and
//   refreshes in the background (`auth.ts:484-494`); a synchronous port cannot
//   own a promise, so a stale read runs the helper inline and still returns
//   the stale value — the observable value is identical, the latency is not.
//   Concurrent cold reads are deduplicated by holding the run lock and
//   re-checking the cache, which is legacy's `_apiKeyHelperInflight` outcome
//   (`:497`) for the value, if not for the concurrency.
// - `_apiKeyHelperEpoch` is kept (`:457-466`, `:512`, `:518`, `:536`) so a
//   [`clear_api_key_helper_cache`] from another thread between the decision to
//   run and the write-back still prevents a stale write.
// - `execa`'s `exitCode: undefined` on a spawn failure prints `exited undefined`
//   in legacy; this port says `could not be started: <os error>` instead.

/// `DEFAULT_API_KEY_HELPER_TTL` (`auth.ts:82`) — 5 minutes.
pub const DEFAULT_API_KEY_HELPER_TTL_MS: u64 = 5 * 60 * 1000;

/// The real trust gate for this executor, in its own file so the crate's
/// module list is not edited from two lanes at once (see that file's header
/// for why it is declared from here).
#[path = "api_key_helper_gate.rs"]
pub mod api_key_helper_gate;

/// Where the effective `apiKeyHelper` came from, in legacy's terms
/// (`auth.ts:359-381`). `ProjectOrLocal` is the only provenance legacy
/// trust-gates, because that is the one a cloned repository controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKeyHelperProvenance {
    /// No helper is configured at all.
    None,
    /// The merged chain — user, project, local, policy, or flag settings.
    Merged,
    /// Bare mode, where legacy reads only the `--settings` flag source
    /// (`auth.ts:240`, `:359-362`).
    Flag,
    /// The value came from `projectSettings` or `localSettings` specifically
    /// (`isApiKeyHelperFromProjectOrLocalSettings`, `auth.ts:370-381`).
    ProjectOrLocal,
}

/// `getConfiguredApiKeyHelper()` (`auth.ts:359-365`): bare mode consults the
/// `flagSettings` source alone, otherwise the merged chain is read. A present
/// but non-string or empty value is not configured, matching the truthiness of
/// `settings.apiKeyHelper` at every legacy call site.
pub fn configured_api_key_helper(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> Option<String> {
    resolve_api_key_helper(bare, paths, enabled, policy).map(|helper| helper.command)
}

struct ResolvedApiKeyHelper {
    command: String,
    provenance: ApiKeyHelperProvenance,
    settings_cwd: PathBuf,
}

/// Bind the executable command and its trust provenance to one parsed value
/// per settings file. The resolved value remains valid across later edits.
fn resolve_api_key_helper(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> Option<ResolvedApiKeyHelper> {
    resolve_api_key_helper_with_reader(bare, paths, enabled, policy, |file| {
        paths.parse_settings_at(file).settings
    })
}

fn resolve_api_key_helper_with_reader(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
    mut read_settings: impl FnMut(&Path) -> Option<serde_json::Value>,
) -> Option<ResolvedApiKeyHelper> {
    use crate::config::{SettingSource, settings_for_source, validate_settings};

    let sources = if bare {
        vec![SettingSource::Flag]
    } else {
        let mut sources = enabled.to_vec();
        for source in [
            SettingSource::Project,
            SettingSource::Local,
            SettingSource::Flag,
            SettingSource::Policy,
        ] {
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        sources
    };
    let mut documents = std::collections::BTreeMap::new();
    for source in &sources {
        if *source == SettingSource::Policy {
            continue;
        }
        for file in paths.files_for_source(*source) {
            documents
                .entry(file.clone())
                .or_insert_with(|| read_settings(&file));
        }
    }
    let policy_settings = (!bare)
        .then(|| settings_for_source(paths, SettingSource::Policy, policy))
        .flatten();
    let inline = paths
        .flag_settings_inline()
        .filter(|value| validate_settings(value).is_ok());
    let source_helper = |source| {
        if source == SettingSource::Policy {
            return policy_settings
                .as_ref()
                .and_then(|settings| settings.get("apiKeyHelper"));
        }
        let from_files = paths
            .files_for_source(source)
            .iter()
            .filter_map(|file| documents.get(file)?.as_ref()?.get("apiKeyHelper"))
            .last();
        if source == SettingSource::Flag {
            return inline
                .and_then(|settings| settings.get("apiKeyHelper"))
                .or(from_files);
        }
        from_files
    };
    if bare {
        let command = source_helper(SettingSource::Flag)?.as_str()?.to_owned();
        return (!command.is_empty()).then_some(ResolvedApiKeyHelper {
            command,
            provenance: ApiKeyHelperProvenance::Flag,
            settings_cwd: paths.cwd.clone(),
        });
    }

    // Apply the settings chain's file de-duplication and source order to the
    // scalar helper field, including an empty value that clears an earlier one.
    let mut effective = None;
    let mut seen_files = BTreeSet::new();
    for source in enabled {
        if *source == SettingSource::Policy {
            effective = source_helper(*source).or(effective);
            continue;
        }
        for file in paths.files_for_source(*source) {
            if seen_files.insert(file.clone()) {
                effective = documents
                    .get(&file)
                    .and_then(Option::as_ref)
                    .and_then(|settings| settings.get("apiKeyHelper"))
                    .or(effective);
            }
        }
        if *source == SettingSource::Flag {
            effective = inline
                .and_then(|settings| settings.get("apiKeyHelper"))
                .or(effective);
        }
    }
    let command = effective?.as_str()?.to_owned();
    if command.is_empty() {
        return None;
    }
    let legacy_file = paths.legacy_user_settings_file();
    let native_declared = enabled
        .iter()
        .chain([SettingSource::Flag, SettingSource::Policy].iter())
        .flat_map(|source| paths.files_for_source(*source))
        .filter(|file| *file != legacy_file)
        .any(|file| {
            documents
                .get(&file)
                .and_then(Option::as_ref)
                .and_then(|settings| settings.get("apiKeyHelper"))
                .and_then(serde_json::Value::as_str)
                == Some(command.as_str())
        })
        || [SettingSource::Flag, SettingSource::Policy]
            .iter()
            .any(|source| {
                source_helper(*source).and_then(serde_json::Value::as_str) == Some(command.as_str())
            });
    if !native_declared {
        return None;
    }
    let provenance = if [SettingSource::Project, SettingSource::Local]
        .iter()
        .any(|source| {
            source_helper(*source).and_then(serde_json::Value::as_str) == Some(command.as_str())
        }) {
        ApiKeyHelperProvenance::ProjectOrLocal
    } else if source_helper(SettingSource::Flag).and_then(serde_json::Value::as_str)
        == Some(command.as_str())
    {
        ApiKeyHelperProvenance::Flag
    } else {
        ApiKeyHelperProvenance::Merged
    };
    Some(ResolvedApiKeyHelper {
        command,
        provenance,
        settings_cwd: paths.cwd.clone(),
    })
}

/// `isApiKeyHelperFromProjectOrLocalSettings()` (`auth.ts:368-381`) — true when
/// the *effective* value is byte-identical to the one in `projectSettings` or
/// `localSettings`. Legacy compares strings, not files, so a user settings file
/// repeating the same command counts as project-sourced too; ported verbatim,
/// warts included, because a gate that "fixed" this would be looser than the
/// thing it guards.
pub(crate) fn api_key_helper_from_project_or_local_settings(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> bool {
    configured_api_key_helper_provenance(false, paths, enabled, policy)
        == ApiKeyHelperProvenance::ProjectOrLocal
}

/// The provenance a gate needs, as one call.
pub fn configured_api_key_helper_provenance(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> ApiKeyHelperProvenance {
    resolve_api_key_helper(bare, paths, enabled, policy)
        .map_or(ApiKeyHelperProvenance::None, |helper| helper.provenance)
}

/// `calculateApiKeyHelperTTL()` (`auth.ts:439-454`) against the process
/// environment.
pub fn calculate_api_key_helper_ttl() -> u64 {
    api_key_helper_ttl_from_env(
        env::var("CLAUDE_CODE_API_KEY_HELPER_TTL_MS")
            .ok()
            .as_deref(),
    )
}

/// The same rule with the variable supplied by the caller, so a test can pin
/// `0` (always stale) and a garbage value without mutating process state.
/// Legacy: any truthy string is `parseInt`ed; a NaN or a negative number logs
/// and falls back to 5 minutes. Note `0` is *accepted* (`parsed >= 0`), which
/// makes every read stale immediately.
pub fn api_key_helper_ttl_from_env(raw: Option<&str>) -> u64 {
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return DEFAULT_API_KEY_HELPER_TTL_MS;
    };
    // `parseInt("600abc") === 600`: JS's prefix parse, not Rust's all-or-nothing.
    let digits: String = raw
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    match digits.parse::<u64>() {
        Ok(parsed) => parsed,
        Err(_) => DEFAULT_API_KEY_HELPER_TTL_MS,
    }
}

/// The observable result of one helper execution — the `execa` subset
/// `auth.ts:562-577` reads: `failed`, `timedOut`, `exitCode`, `stderr`, `stdout`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiKeyHelperRun {
    /// Spawn failed or the process did not exit 0.
    pub failed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub stderr: String,
    pub stdout: String,
    /// Present when the spawn itself failed; legacy has no `result.failed`
    /// without an exit code, so this is the ported divergence noted above.
    pub spawn_error: Option<String>,
}

/// The command seam. `shell: true` (`auth.ts:563`) means the whole configured
/// string is one shell script, so a recording fake can prove execution without
/// a process, and the real implementation stays the audited one
/// `rust/ide.rs:1612 RealShellRunner` already uses (`cmd /C` / `sh -c`).
pub trait ApiKeyHelperRunner {
    /// Run `command` in a shell, waiting at most `timeout_ms`.
    fn run(&self, command: &str, timeout_ms: u64) -> ApiKeyHelperRun;
}

/// `_executeApiKeyHelper`'s `execa(cmd, { shell: true, timeout: 10*60*1000 })`.
pub struct RealApiKeyHelperRunner;

/// `10 * 60 * 1000` (`auth.ts:564`).
pub const API_KEY_HELPER_TIMEOUT_MS: u64 = 10 * 60 * 1000;

const MAX_API_KEY_HELPER_STDOUT_BYTES: usize = 16 * 1024;
const MAX_API_KEY_HELPER_STDERR_BYTES: usize = 64 * 1024;

/// Non-secret helper configuration variables that contain credential-shaped
/// words (such as `API_KEY`) but are explicitly allowed to reach `apiKeyHelper`.
const API_KEY_HELPER_ALLOWED_ENV_VARS: &[&str] = &["CLAUDE_CODE_API_KEY_HELPER_TTL_MS"];

#[cfg(test)]
fn is_api_key_helper_secret_env_name(name: &str) -> bool {
    crate::security::is_subprocess_credential_env_name_except(name, API_KEY_HELPER_ALLOWED_ENV_VARS)
}

fn scrub_api_key_helper_environment(command: &mut std::process::Command) {
    crate::security::scrub_command_credential_env_except(command, API_KEY_HELPER_ALLOWED_ENV_VARS);
}

impl ApiKeyHelperRunner for RealApiKeyHelperRunner {
    fn run(&self, command: &str, timeout_ms: u64) -> ApiKeyHelperRun {
        use std::io::Read;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Both pipes MUST be requested. `Command::spawn` defaults them to
        // `inherit`, which leaves `child.stdout`/`child.stderr` as `None`, so the
        // `take()`s below yield nothing and every helper silently returns an
        // empty key with `failed: false` — the shape the legacy `execa` call
        // (`auth.ts:563`, which captures both streams) can never produce.
        // Caught only by spawning a real child: the recording fakes for this
        // trait return `ApiKeyHelperRun` directly and cannot see the spawn setup.
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", command])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        scrub_api_key_helper_environment(&mut cmd);
        let child = cmd.spawn();

        let child = match child {
            Ok(child) => child,
            Err(error) => {
                return ApiKeyHelperRun {
                    failed: true,
                    timed_out: false,
                    exit_code: None,
                    stderr: String::new(),
                    stdout: String::new(),
                    spawn_error: Some(error.to_string()),
                };
            }
        };

        // A watchdog, because `Child::wait` has no deadline and reading stdout
        // would otherwise block forever on a helper that hangs. Killing the
        // child closes its pipes, which is what unblocks the read below.
        //
        // The child sits behind a Mutex so the watchdog and this thread can
        // both reach it: `Child` is not `Copy`, so the previous shape — moving
        // it into the closure and then using it again below — cannot compile.
        // Neither side may hold the lock across a BLOCKING wait, or the
        // watchdog could never kill and the deadline would be decorative; so
        // the watchdog only ever `try_wait`s, and the reaping loop below polls
        // `try_wait` in bounded steps instead of calling `wait`.
        let child = std::sync::Arc::new(std::sync::Mutex::new(child));

        // Taken before the child is shared, so the pipe handles are owned by
        // this thread and reading them never contends with the watchdog.
        let mut stdout_pipe = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stdout
            .take();
        let stderr_pipe = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stderr
            .take();

        let killed = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&killed);
        let watchdog_child = std::sync::Arc::clone(&child);
        let watchdog = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            loop {
                if started.elapsed() >= std::time::Duration::from_millis(timeout_ms) {
                    // Take the pid and RELEASE THE LOCK before calling out to
                    // `taskkill`: a process spawn under a lock the reaping loop
                    // also needs is how a wedged Windows tool binary could hang
                    // the credential path indefinitely.
                    let pid = {
                        let mut child = watchdog_child
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        // Only meaningful while the child is still ours to kill.
                        if child.try_wait().ok().flatten().is_some() {
                            None
                        } else {
                            flag.store(true, Ordering::SeqCst);
                            Some(child.id())
                        }
                    };
                    // The direct kill is not enough on Windows. The runner spawns
                    // through `cmd /C`, so a helper that exec'd something else
                    // leaves a GRANDCHILD holding the inherited pipe write-handles;
                    // killing `cmd` does not close them, and the drain below then
                    // blocks on a read that will never see EOF — measured: with
                    // `setTimeout(()=>{},…)` under a 1500 ms deadline the read was
                    // still parked 60 s later, in a suite that had already
                    // reported the child as killed.
                    //
                    // `taskkill /T` walks the tree and runs FIRST, because killing
                    // the direct child destroys the parent link it needs. Its own
                    // failure falls back to the plain kill, which is what worked
                    // before and is still correct for a helper with no children.
                    //
                    // Recorded divergence: legacy's `execa` has no tree-kill at all
                    // (`node_modules/execa/lib/terminate/kill.js` — `kill(signal)`
                    // on the direct child only, with `forceKillAfterDelay`
                    // re-signalling the SAME pid), so a legacy `apiKeyHelper` that
                    // spawns a grandchild hangs on exactly this path. The divergence
                    // is therefore on a case where the original does NOT terminate,
                    // not on one where it does.
                    let treed = pid.is_some_and(|pid| {
                        std::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .is_ok_and(|status| status.success())
                    });
                    if pid.is_some() && !treed {
                        let mut child = watchdog_child
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let _ = child.kill();
                    }
                    return;
                }
                {
                    let mut child = watchdog_child
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });

        // Both pipes are drained CONCURRENTLY. Reading stdout to EOF first and
        // stderr second deadlocks on any helper that writes more to stderr than
        // the OS pipe buffer holds (~64 KB on Windows): the child blocks in
        // `WriteFile(stderr)`, so it never exits, so stdout never reaches EOF,
        // and the read below would wait for a deadline the watchdog cannot
        // usefully enforce. Legacy's `execa({shell:true})` collects the streams
        // in parallel, which is the behaviour being matched here.
        let stdout_reader = std::thread::spawn(move || {
            stdout_pipe
                .map(|pipe| read_bounded_process_output(pipe, MAX_API_KEY_HELPER_STDOUT_BYTES))
                .unwrap_or_else(|| Ok((String::new(), false)))
        });
        let stderr_reader = std::thread::spawn(move || {
            stderr_pipe
                .map(|pipe| read_bounded_process_output(pipe, MAX_API_KEY_HELPER_STDERR_BYTES))
                .unwrap_or_else(|| Ok((String::new(), false)))
        });
        let (stdout, stdout_truncated, stdout_read_error) = match stdout_reader.join() {
            Ok(Ok((text, truncated))) => (text, truncated, None),
            Ok(Err(error)) => (String::new(), false, Some(error.to_string())),
            Err(_) => (
                String::new(),
                false,
                Some("stdout reader panicked".to_owned()),
            ),
        };
        let (mut stderr, stderr_truncated, stderr_read_error) = match stderr_reader.join() {
            Ok(Ok((text, truncated))) => (text, truncated, None),
            Ok(Err(error)) => (String::new(), false, Some(error.to_string())),
            Err(_) => (
                String::new(),
                false,
                Some("stderr reader panicked".to_owned()),
            ),
        };
        if stderr_truncated {
            stderr.push_str("\n[apiKeyHelper stderr truncated after 64 KiB]");
        }
        if stdout_truncated {
            stderr.push_str("\n[apiKeyHelper stdout exceeded the 16 KiB credential limit]");
        }
        if let Some(error) = &stdout_read_error {
            stderr.push_str(&format!(
                "\n[apiKeyHelper stdout could not be fully read: {error}]"
            ));
        }
        if let Some(error) = &stderr_read_error {
            stderr.push_str(&format!(
                "\n[apiKeyHelper stderr could not be fully read: {error}]"
            ));
        }

        // Pipes are closed, so the child should be gone or going. `kill` can
        // still fail, so this reap is bounded rather than trusted.
        let reaping_started = std::time::Instant::now();
        let status = loop {
            let polled = child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_wait();
            match polled {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if reaping_started.elapsed()
                        >= std::time::Duration::from_millis(timeout_ms + 60_000)
                    {
                        killed.store(true, Ordering::SeqCst);
                        break Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "apiKeyHelper process would not be reaped after the deadline",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => break Err(error),
            }
        };
        let _ = watchdog.join();

        let exit_code = status
            .as_ref()
            .ok()
            .and_then(std::process::ExitStatus::code);
        ApiKeyHelperRun {
            failed: killed.load(Ordering::SeqCst)
                || stdout_truncated
                || stdout_read_error.is_some()
                || stderr_read_error.is_some()
                || status.as_ref().map_or(true, |status| !status.success()),
            timed_out: killed.load(Ordering::SeqCst),
            exit_code,
            stderr,
            stdout,
            spawn_error: status.as_ref().err().map(std::string::ToString::to_string),
        }
    }
}

fn read_bounded_process_output(
    mut reader: impl std::io::Read,
    limit: usize,
) -> std::io::Result<(String, bool)> {
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let retained = read.min(limit.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&buffer[..retained]);
        truncated |= retained < read;
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string()))?;
    Ok((text, truncated))
}

#[cfg(test)]
mod api_key_helper_env_scrub_tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::MutexGuard;

    struct ScopedTestEnv {
        saved: Vec<(&'static str, Option<OsString>)>,
        _lock: MutexGuard<'static, ()>,
    }

    impl ScopedTestEnv {
        fn new(entries: &[(&'static str, &str)]) -> Self {
            let lock = crate::env_guard::lock_test_env();
            let saved = entries
                .iter()
                .map(|(name, _)| (*name, env::var_os(name)))
                .collect();
            for (name, value) in entries {
                // SAFETY: the binary-wide test environment lock is held.
                unsafe { env::set_var(name, value) };
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for ScopedTestEnv {
        fn drop(&mut self) {
            for (name, previous) in self.saved.drain(..) {
                // SAFETY: the lock is still owned by self while restoring.
                unsafe {
                    match previous {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn api_key_helper_env_policy_scrubs_secrets_and_keeps_system_and_helper_vars() {
        for secret in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CODENESS_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AZURE_CLIENT_SECRET",
            "INPUT_OPENAI_API_KEY",
            "CUSTOM_VAULT_ACCESS_TOKEN",
            "SYNTHETIC_CLIENT_CERTIFICATE_PATH",
        ] {
            assert!(
                is_api_key_helper_secret_env_name(secret),
                "{secret} must be scrubbed from apiKeyHelper children"
            );
        }

        for benign in [
            "PATH",
            "TEMP",
            "TMP",
            "HOME",
            "USERPROFILE",
            "SYSTEMROOT",
            "COMSPEC",
            "CLAUDE_CODE_API_KEY_HELPER_TTL_MS",
            "CODENESS_HELPER_BENIGN_MARKER",
        ] {
            assert!(
                !is_api_key_helper_secret_env_name(benign),
                "{benign} must remain available to apiKeyHelper children"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn api_key_helper_child_does_not_inherit_synthetic_secret_env_vars() {
        let secret_entries = [
            ("ANTHROPIC_API_KEY", "synthetic-anthropic-secret-marker"),
            ("OPENAI_API_KEY", "synthetic-openai-secret-marker"),
            ("CODENESS_API_KEY", "synthetic-codeness-secret-marker"),
            ("AWS_SECRET_ACCESS_KEY", "synthetic-aws-secret-marker"),
            ("GITHUB_TOKEN", "synthetic-github-token-marker"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "synthetic-oauth-token-marker"),
            ("INPUT_SYNTHETIC_API_KEY", "synthetic-input-secret-marker"),
            ("CUSTOM_VAULT_ACCESS_TOKEN", "synthetic-vault-token-marker"),
        ];
        let _env = ScopedTestEnv::new(&[
            secret_entries[0],
            secret_entries[1],
            secret_entries[2],
            secret_entries[3],
            secret_entries[4],
            secret_entries[5],
            secret_entries[6],
            secret_entries[7],
            ("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "45000"),
            ("CODENESS_HELPER_BENIGN_MARKER", "synthetic-benign-keep"),
        ]);

        // Inspect the full environment block received by the spawned child via `cmd /C set`.
        let env_dump = RealApiKeyHelperRunner.run("set", 10_000);
        assert!(
            !env_dump.failed && !env_dump.timed_out && env_dump.exit_code == Some(0),
            "env dump helper should succeed: failed={}, timed_out={}, exit={:?}, stderr={:?}",
            env_dump.failed,
            env_dump.timed_out,
            env_dump.exit_code,
            env_dump.stderr
        );
        let child_env: std::collections::BTreeMap<String, String> = env_dump
            .stdout
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                Some((
                    key.to_ascii_uppercase(),
                    value.trim_end_matches('\r').to_owned(),
                ))
            })
            .collect();

        for (name, synthetic_value) in secret_entries {
            assert!(
                !child_env.contains_key(name),
                "secret env var {name} must not be inherited by apiKeyHelper child"
            );
            assert!(
                !env_dump.stdout.contains(synthetic_value),
                "synthetic secret value for {name} leaked into apiKeyHelper child env"
            );
        }
        assert!(
            child_env.contains_key("PATH"),
            "standard PATH must remain available to apiKeyHelper child"
        );
        assert_eq!(
            child_env
                .get("CLAUDE_CODE_API_KEY_HELPER_TTL_MS")
                .map(String::as_str),
            Some("45000"),
            "explicitly allowed helper TTL var must remain available"
        );
        assert_eq!(
            child_env
                .get("CODENESS_HELPER_BENIGN_MARKER")
                .map(String::as_str),
            Some("synthetic-benign-keep"),
            "unrelated non-secret env var must remain available"
        );

        let key = run_api_key_helper(
            "echo synthetic-helper-returned-key",
            &RealApiKeyHelperRunner,
            10_000,
        )
        .expect("run_api_key_helper should return synthetic stdout key");
        assert_eq!(key, "synthetic-helper-returned-key");
        // Emit more than 64 KiB in a few writes so cmd's loop overhead stays
        // well within the watchdog deadline even on a busy Windows runner.
        let oversized = RealApiKeyHelperRunner.run(
            &format!("for /L %i in (1,1,64) do @echo {}", "x".repeat(1024)),
            10_000,
        );
        assert!(!oversized.timed_out, "synthetic output helper timed out");
        assert_eq!(oversized.exit_code, Some(0));
        assert!(oversized.failed);
        assert_eq!(oversized.stdout.len(), 16 * 1024);
    }

    #[test]
    fn bounded_helper_output_caps_retained_bytes_and_drains_the_pipe() {
        use std::io::{self, Read};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountingReader {
            remaining: usize,
            read_bytes: Arc<AtomicUsize>,
        }

        impl Read for CountingReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let count = self.remaining.min(output.len());
                output[..count].fill(b'x');
                self.remaining -= count;
                self.read_bytes.fetch_add(count, Ordering::Relaxed);
                Ok(count)
            }
        }

        let input_bytes = 1024 * 1024;
        let read_bytes = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            remaining: input_bytes,
            read_bytes: Arc::clone(&read_bytes),
        };
        let (text, truncated) = super::read_bounded_process_output(reader, 16 * 1024)
            .expect("read and drain synthetic helper output");

        assert_eq!(text.len(), 16 * 1024);
        assert!(truncated);
        assert_eq!(read_bytes.load(Ordering::Relaxed), input_bytes);

        let exact = vec![b'x'; 16 * 1024];
        let (text, truncated) = super::read_bounded_process_output(exact.as_slice(), exact.len())
            .expect("accept exact helper output limit");
        assert_eq!(text.len(), exact.len());
        assert!(!truncated);

        let over = vec![b'x'; 16 * 1024 + 1];
        let (text, truncated) = super::read_bounded_process_output(over.as_slice(), 16 * 1024)
            .expect("read and flag one byte beyond the limit");
        assert_eq!(text.len(), 16 * 1024);
        assert!(truncated);
    }
}

/// What the gate is asked. `is_non_interactive` mirrors legacy's second escape
/// hatch (`auth.ts:552`, `:600`): a `-p` run has no dialog to wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiKeyHelperRequest {
    pub provenance: ApiKeyHelperProvenance,
    pub is_non_interactive: bool,
}

/// The seam the trust lane wraps. Returning `false` must be indistinguishable
/// from "no helper configured" at the call site, because that is legacy's
/// behaviour (`auth.ts:551-559` returns `null` after logging, it does not
/// throw).
pub trait ApiKeyHelperGate {
    fn may_execute(&self, request: ApiKeyHelperRequest) -> bool;
}

/// No policy of its own — the placeholder that lets the executor exist before
/// a gate is wired. NOT a statement that execution is safe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AllowAllHelperExecution;

impl ApiKeyHelperGate for AllowAllHelperExecution {
    fn may_execute(&self, _request: ApiKeyHelperRequest) -> bool {
        true
    }
}

#[derive(Clone)]
struct ApiKeyHelperCache {
    value: String,
    cache_identity: [u8; 32],
    timestamp_ms: u64,
}

impl std::fmt::Debug for ApiKeyHelperCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiKeyHelperCache")
            .field("value", &"[REDACTED]")
            .field("cache_identity", &"[REDACTED]")
            .field("timestamp_ms", &self.timestamp_ms)
            .finish()
    }
}

impl Drop for ApiKeyHelperCache {
    fn drop(&mut self) {
        let _ = credential_document::ZeroizingString::new(std::mem::take(&mut self.value));
    }
}

#[cfg(test)]
mod auth_http_and_secret_hardening_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::Duration;

    fn read_http_request_head(stream: &mut std::net::TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn readable_nonempty_file_reads_only_one_byte() {
        use std::io::Cursor;

        let directory = tempfile::tempdir().expect("synthetic cert directory");
        let empty = directory.path().join("empty.pem");
        let nonempty = directory.path().join("nonempty.pem");
        std::fs::write(&empty, b"").unwrap();
        std::fs::write(&nonempty, vec![b'x'; 1024 * 1024]).unwrap();
        assert!(!readable_nonempty_file(&empty));
        assert!(readable_nonempty_file(&nonempty));
        assert!(!readable_nonempty_file(
            &directory.path().join("missing.pem")
        ));

        let mut reader = Cursor::new(b"large synthetic PEM body");
        assert!(read_nonempty_byte(&mut reader));
        assert_eq!(reader.position(), 1);
    }

    fn synthetic_stored_oauth(access_token: &str, refresh_token: Option<&str>) -> StoredOAuth {
        StoredOAuth {
            access_token: access_token.to_owned(),
            refresh_token: refresh_token.map(str::to_owned),
            expires_at: Some(1_900_000_000),
            scopes: vec!["user:profile".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: Some(OauthAccountInfo {
                account_uuid: "synthetic-account-uuid".to_owned(),
                email_address: "synthetic@example.invalid".to_owned(),
                ..OauthAccountInfo::default()
            }),
        }
    }

    #[test]
    fn oauth_endpoints_require_https_except_for_loopback_and_reject_url_extras() {
        let accepted = [
            ("https://auth.example/token", "https", "auth.example"),
            ("http://localhost:123/token", "http", "localhost"),
            ("http://127.0.0.1:123/token", "http", "127.0.0.1"),
            ("http://[::1]:123/token", "http", "[::1]"),
        ];

        for (value, expected_scheme, expected_host) in accepted {
            let url = validate_oauth_endpoint(value).unwrap_or_else(|error| {
                panic!("expected OAuth endpoint to be accepted ({value}): {error:#}")
            });
            assert_eq!(url.scheme(), expected_scheme, "{value}");
            assert_eq!(url.host_str(), Some(expected_host), "{value}");
        }

        let rejected = [
            "http://auth.example/token",
            "ftp://localhost/token",
            "https://user:password@auth.example/token",
            "https://@auth.example/token",
            "https:/@auth.example/token",
            "https:////@auth.example/token",
            r"https:\@auth.example\token",
            "https://auth.example/token?client=synthetic",
            "https://auth.example/token?",
            "https://auth.example/token#callback",
            "https://auth.example/token#",
            "https://[invalid/token",
        ];

        for value in rejected {
            assert!(
                validate_oauth_endpoint(value).is_err(),
                "OAuth endpoint policy must reject {value}"
            );
        }

        // WHATWG parsing removes these bytes before the empty user-info
        // delimiter check sees the authority. Keep every slash/backslash form
        // of that normalization under test using the actual url crate.
        for control in ['\t', '\n', '\r'] {
            for separator in ["/", "\\"] {
                let value = format!("https:{separator}{control}{separator}@auth.example/token");
                assert!(
                    validate_oauth_endpoint(&value).is_err(),
                    "control-byte authority must be rejected before URL normalization: {value:?}"
                );
            }
        }
        let path_tab = validate_oauth_endpoint("https://auth.example/to\tken")
            .expect("WHATWG path normalization remains supported");
        assert_eq!(path_tab.path(), "/token");
    }

    #[test]
    fn oauth_expiry_buffer_boundary_is_inclusive_and_overflow_safe() {
        let now = 1_700_000_000_u64;
        assert!(!oauth_expired_with_buffer_at(None, now));
        assert!(!oauth_expired_with_buffer_at(Some(now + 301), now));
        assert!(oauth_expired_with_buffer_at(Some(now + 300), now));
        assert!(oauth_expired_with_buffer_at(Some(now + 1), now));
        assert!(oauth_expired_with_buffer_at(Some(now), now));
        assert!(oauth_expired_with_buffer_at(Some(now - 1), now));
        assert!(oauth_expired_with_buffer_at(Some(u64::MAX), u64::MAX - 100));
    }

    #[test]
    fn bearer_auth_http_requests_refuse_redirects_without_forwarding_authorization() {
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
                        let _ = read_http_request_head(&mut stream);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect origin");
        let origin_port = origin_listener.local_addr().unwrap().port();
        let origin_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = origin_listener.accept().expect("accept origin request");
                let _ = read_http_request_head(&mut stream);
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{target_port}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let origin_base = format!("http://127.0.0.1:{origin_port}");
        let synthetic_token = "synthetic-bearer-token-no-redirect";

        assert!(
            fetch_profile_from_token_with_base(synthetic_token, &origin_base).is_none(),
            "profile fetch must reject 302 redirect instead of following it"
        );

        let mut stored = synthetic_stored_oauth(synthetic_token, Some("synthetic-refresh-token"));
        let roles_err = fetch_and_store_user_roles_with_base(&mut stored, &origin_base)
            .expect_err("roles fetch must reject 302 redirect");
        assert!(
            roles_err.to_string().contains("HTTP 302"),
            "unexpected roles error: {roles_err:#}"
        );

        let key_err = create_api_key_with_base(synthetic_token, &origin_base)
            .expect_err("API key creation must reject 302 redirect");
        assert!(
            key_err.to_string().contains("HTTP 302"),
            "unexpected create_api_key error: {key_err:#}"
        );

        origin_thread.join().expect("origin server join");
        target_done.store(true, Ordering::SeqCst);
        target_thread.join().expect("target server join");

        assert!(
            !target_hit.load(Ordering::SeqCst),
            "redirect target must never receive a forwarded Bearer request"
        );
    }

    #[test]
    fn bearer_auth_http_requests_reject_oversized_response_bodies() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind oversize server");
        let port = listener.local_addr().unwrap().port();
        let oversized_padding = "x".repeat(MAX_OAUTH_RESPONSE_BYTES + 128);
        let oversized_json =
            format!(r#"{{"raw_key":"synthetic","padding":"{oversized_padding}"}}"#);
        let server_body = Arc::new(oversized_json);
        let server_body_bg = Arc::clone(&server_body);

        let server_thread = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept oversize request");
                let _ = read_http_request_head(&mut stream);
                // Intentionally omit Content-Length so the client must enforce its
                // streaming `take(limit + 1)` cap rather than trusting headers.
                let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(server_body_bg.as_bytes());
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let synthetic_token = "synthetic-bearer-token-oversize";

        assert!(
            fetch_profile_from_token_with_base(synthetic_token, &base).is_none(),
            "profile fetch must reject oversized response body"
        );

        let mut stored = synthetic_stored_oauth(synthetic_token, None);
        let roles_err = fetch_and_store_user_roles_with_base(&mut stored, &base)
            .expect_err("roles fetch must reject oversized response body");
        assert!(
            roles_err.to_string().contains("byte limit"),
            "unexpected roles oversize error: {roles_err:#}"
        );

        let key_err = create_api_key_with_base(synthetic_token, &base)
            .expect_err("create_api_key must reject oversized response body");
        assert!(
            key_err.to_string().contains("byte limit"),
            "unexpected create_api_key oversize error: {key_err:#}"
        );

        server_thread.join().expect("oversize server join");
    }

    #[test]
    fn api_key_helper_cache_and_stored_oauth_redact_debug_and_zeroize_on_drop() {
        let synthetic_helper_secret = "synthetic-helper-api-key-99887766";
        let cache = ApiKeyHelperCache {
            value: synthetic_helper_secret.to_owned(),
            cache_identity: [0; 32],
            timestamp_ms: 1_700_000_000_000,
        };
        let cache_debug = format!("{cache:?}");
        assert!(
            !cache_debug.contains(synthetic_helper_secret),
            "ApiKeyHelperCache Debug output must never leak cached secret: {cache_debug}"
        );
        assert!(
            cache_debug.contains("[REDACTED]"),
            "ApiKeyHelperCache Debug output must show redacted marker: {cache_debug}"
        );
        credential_document::reset_thread_zeroized_bytes();
        drop(cache);
        assert!(
            credential_document::thread_zeroized_bytes() >= synthetic_helper_secret.len(),
            "dropping ApiKeyHelperCache must volatile-zeroize its cached secret bytes"
        );

        let synthetic_access = "synthetic-oauth-access-44556677";
        let synthetic_refresh = "synthetic-oauth-refresh-11223344";
        let stored = synthetic_stored_oauth(synthetic_access, Some(synthetic_refresh));
        let stored_debug = format!("{stored:?}");
        assert!(
            !stored_debug.contains(synthetic_access),
            "StoredOAuth Debug output must never leak access_token: {stored_debug}"
        );
        assert!(
            !stored_debug.contains(synthetic_refresh),
            "StoredOAuth Debug output must never leak refresh_token: {stored_debug}"
        );
        assert!(
            stored_debug.contains("<redacted>"),
            "StoredOAuth Debug output must show redacted marker: {stored_debug}"
        );
        credential_document::reset_thread_zeroized_bytes();
        drop(stored);
        assert!(
            credential_document::thread_zeroized_bytes()
                >= synthetic_access.len() + synthetic_refresh.len(),
            "dropping StoredOAuth must volatile-zeroize access_token and refresh_token"
        );
    }
}

/// `_apiKeyHelperCache` / `_apiKeyHelperEpoch` (`auth.ts:460-466`). The epoch
/// stands in for legacy's "an orphaned execution must not clobber a newer
/// cache" guard.
static API_KEY_HELPER_CACHE: Mutex<Option<ApiKeyHelperCache>> = Mutex::new(None);
static API_KEY_HELPER_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Serializes the spawn itself, so two threads on a cold cache run the helper
/// once (legacy's `_apiKeyHelperInflight` dedup, `auth.ts:496-497`).
static API_KEY_HELPER_RUN: Mutex<()> = Mutex::new(());

fn helper_epoch() -> u64 {
    API_KEY_HELPER_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

fn helper_cache() -> std::sync::MutexGuard<'static, Option<ApiKeyHelperCache>> {
    API_KEY_HELPER_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `clearApiKeyHelperCache()` (`auth.ts:589-593`) — drops the cached key and
/// bumps the epoch so an in-flight run cannot write back over a newer setting.
/// Legacy calls this on a settings change (`onChangeAppState.ts:158`) and after
/// a 401 clears the key (`withRetry.ts:774`); neither has a Rust call site yet,
/// which is recorded as a wiring request rather than guessed at here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_api_key_helper_cache() {
    API_KEY_HELPER_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *helper_cache() = None;
}

/// `getApiKeyFromApiKeyHelperCached()` (`auth.ts:585-587`) — the sync, no-exec
/// reader. `Some(" ")` is legacy's failure sentinel (`:533`), kept verbatim:
/// callers must not fall back to OAuth on a helper that errored, and a single
/// space is what legacy hands them.
pub fn api_key_helper_cached_value() -> Option<String> {
    helper_cache().as_ref().map(|cache| cache.value.clone())
}

/// Whether a cached key is present, for callers (and tests) that must not read
/// the key itself.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn api_key_helper_cache_is_populated() -> bool {
    helper_cache().is_some()
}

/// `_executeApiKeyHelper` (`auth.ts:542-578`) minus the trust check, which is
/// the gate's job, plus the `failed`/`timedOut`/empty-stdout error strings
/// legacy builds at `:567-576`.
fn run_api_key_helper(
    command: &str,
    runner: &dyn ApiKeyHelperRunner,
    timeout_ms: u64,
) -> Result<String> {
    let result = runner.run(command, timeout_ms);
    if let Some(reason) = &result.spawn_error
        && result.failed
    {
        bail!("apiKeyHelper could not be started: {reason}");
    }
    if result.failed {
        let why = if result.timed_out {
            "timed out".to_owned()
        } else {
            format!("exited {}", result.exit_code.map_or(-1, i64::from))
        };
        let stderr = result.stderr.trim();
        return Err(if stderr.is_empty() {
            anyhow::anyhow!("{why}")
        } else {
            anyhow::anyhow!("{why}: {stderr}")
        });
    }
    let stdout = result.stdout.trim();
    if stdout.is_empty() {
        bail!("did not return a value");
    }
    Ok(stdout.to_owned())
}

/// `getApiKeyFromApiKeyHelper()` (`auth.ts:473-503`) with `_runAndCache`
/// (`:505-540`) inlined.
///
/// `Ok(None)` means legacy's `return null`: no helper is configured (`:476`), or
/// the gate refused this execution (`:551-559`). `Some(value)` is the key, which
/// can be the one-space failure sentinel `Some(" ")` exactly as legacy produces
/// it at `:533`.
///
/// `Err` is the one recorded deviation from legacy's *value* semantics: legacy
/// catches the helper failure, prints `apiKeyHelper failed: <detail>`
/// (`:521`) and hands the caller `' '`. The side effects are ported verbatim —
/// the `' '` sentinel is cached first, so a caller that ignores this error still
/// cannot fall back to OAuth — and the message text is legacy's own, so the
/// non-throwing shape is `let key = helper(...).unwrap_or_else(|_| Some(" ".into()))`.
/// Surfacing it at all is deliberate: a settings file the operator wrote should
/// not fail silently in a port that has no `chalk.red` console.
///
/// `now_ms` is injectable because the TTL is the thing under test and a test
/// that waits five minutes for it is a test nobody reruns.
pub fn get_api_key_from_api_key_helper(
    bare: bool,
    is_non_interactive: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
    runner: &dyn ApiKeyHelperRunner,
    gate: &dyn ApiKeyHelperGate,
    now_ms: u64,
) -> Result<Option<String>> {
    let Some(helper) = resolve_api_key_helper(bare, paths, enabled, policy) else {
        return Ok(None);
    };
    get_api_key_from_resolved_helper(&helper, is_non_interactive, runner, gate, now_ms)
}

fn get_api_key_from_resolved_helper(
    helper: &ResolvedApiKeyHelper,
    is_non_interactive: bool,
    runner: &dyn ApiKeyHelperRunner,
    gate: &dyn ApiKeyHelperGate,
    now_ms: u64,
) -> Result<Option<String>> {
    get_api_key_from_resolved_helper_with_ttl(
        helper,
        is_non_interactive,
        runner,
        gate,
        now_ms,
        calculate_api_key_helper_ttl(),
    )
}

fn get_api_key_from_resolved_helper_with_ttl(
    helper: &ResolvedApiKeyHelper,
    is_non_interactive: bool,
    runner: &dyn ApiKeyHelperRunner,
    gate: &dyn ApiKeyHelperGate,
    now_ms: u64,
    ttl: u64,
) -> Result<Option<String>> {
    let cache_identity = helper_cache_identity(helper);
    let request = ApiKeyHelperRequest {
        provenance: helper.provenance,
        is_non_interactive,
    };

    // Fast path: a fresh cache consults the gate but never spawns.
    // CORRECTION (r54-b12): this arm is NOT pinned by a test. The comment here
    // used to name a "second call within TTL does not re-run" test, and no such
    // test exists in this repo — there is no recording `ApiKeyHelperRunner`
    // fake at all (`RealApiKeyHelperRunner` at `:1613` is the only
    // implementation), so neither this arm nor the TTL/stale arms below have
    // ever been executed by the suite. Recorded rather than papered over:
    // closing it needs a fake plus cache-state isolation, because the cache is
    // a process-global `static` and `anthropic_api_key_with_source` now READS
    // it — a test that populates it can flip the existing
    // `provenance_*_api_key_helper_*` assertions depending on test order.
    // See BLOCKERS.md B12's remainders.
    let stale = {
        let cache = helper_cache();
        match cache.as_ref() {
            Some(cached)
                if cached.cache_identity == cache_identity
                    && now_ms.saturating_sub(cached.timestamp_ms) < ttl =>
            {
                return if gate.may_execute(request) {
                    Ok(Some(cached.value.clone()))
                } else {
                    Ok(None)
                };
            }
            // Stale: legacy hands back the stale value now and refreshes behind
            // it (`auth.ts:482-494`).
            Some(cached) if cached.cache_identity == cache_identity => Some(cached.value.clone()),
            Some(_) => None,
            None => None,
        }
    };
    execute_and_cache(
        &helper.command,
        cache_identity,
        request,
        stale.is_none(),
        stale.as_deref(),
        runner,
        gate,
        now_ms,
    )
    .map(Some)
}

fn helper_cache_identity(helper: &ResolvedApiKeyHelper) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update((helper.command.len() as u64).to_le_bytes());
    digest.update(helper.command.as_bytes());
    digest.update([helper.provenance as u8]);
    digest.update(helper.settings_cwd.as_os_str().to_string_lossy().as_bytes());
    digest.finalize().into()
}

/// The spawn + write-back half of `_runAndCache`, under the run lock so a
/// concurrent cold read waits and then finds the value the first run cached,
/// rather than executing the helper twice (legacy's `_apiKeyHelperInflight`
/// dedup, `auth.ts:496-502`).
fn execute_and_cache(
    command: &str,
    cache_identity: [u8; 32],
    request: ApiKeyHelperRequest,
    is_cold: bool,
    stale: Option<&str>,
    runner: &dyn ApiKeyHelperRunner,
    gate: &dyn ApiKeyHelperGate,
    now_ms: u64,
) -> Result<String> {
    let epoch = helper_epoch();
    let _run = API_KEY_HELPER_RUN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Whoever waited behind that lock may be re-running a read the thread that
    // won it has since resolved; legacy's dedup returns the same promise. The
    // cache is authoritative only if it is still fresh and no settings change
    // (epoch bump) happened while we waited.
    if epoch == helper_epoch() {
        let cache = helper_cache();
        if let Some(cached) = cache.as_ref()
            && cached.cache_identity == cache_identity
        {
            let ttl = calculate_api_key_helper_ttl();
            let fresh = now_ms.saturating_sub(cached.timestamp_ms) < ttl;
            let someone_else_ran = cached.timestamp_ms > 0 && now_ms >= cached.timestamp_ms;
            if fresh && is_cold && someone_else_ran {
                return Ok(cached.value.clone());
            }
        }
    }

    // The gate is consulted per execution, not per read — a key already in the
    // cache survives a lost trust state in legacy too, because
    // `_apiKeyHelperCache` is only dropped by `clearApiKeyHelperCache`
    // (`auth.ts:589`), never by the trust check.
    if !gate.may_execute(request) {
        // Legacy returns `null` here after logging; nothing is executed and
        // nothing is cached.
        return Err(anyhow::anyhow!(
            "apiKeyHelper executed before workspace trust is confirmed"
        ));
    }

    match run_api_key_helper(command, runner, API_KEY_HELPER_TIMEOUT_MS) {
        Ok(value) => {
            if helper_epoch() == epoch {
                *helper_cache() = Some(ApiKeyHelperCache {
                    value: value.clone(),
                    cache_identity,
                    timestamp_ms: now_ms,
                });
            }
            Ok(value)
        }
        Err(error) => {
            if helper_epoch() != epoch {
                // An orphaned execution must not touch module state; legacy
                // returns the sentinel without caching (`auth.ts:518`).
                return Ok(" ".to_owned());
            }
            let mut cache = helper_cache();
            // SWR: a transient failure must not replace a working key with the
            // sentinel, and the timestamp is bumped so the next call does not
            // hammer-retry (`auth.ts:528-531`).
            if !is_cold
                && let Some(existing) = cache.as_ref()
                && existing.value != " "
            {
                let value = existing.value.clone();
                *cache = Some(ApiKeyHelperCache {
                    value: value.clone(),
                    cache_identity,
                    timestamp_ms: now_ms,
                });
                return Ok(value);
            }
            drop(cache);
            // Cold cache or a prior error: cache `' '` so callers cannot fall
            // back to OAuth (`auth.ts:532-534`).
            *helper_cache() = Some(ApiKeyHelperCache {
                value: " ".to_owned(),
                cache_identity,
                timestamp_ms: now_ms,
            });
            let _ = stale;
            Err(error)
        }
    }
}

/// The one answer `config::Settings::load` needs when its own credential
/// sources ran out and an `apiKeyHelper` is configured (B12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiKeyHelperCredential {
    /// Nothing is configured — legacy's `getConfiguredApiKeyHelper()` returning
    /// `undefined` (`auth.ts:476`, `:359-365`), which means the caller falls
    /// through to whatever it would have done before this function existed.
    NotConfigured,
    /// A helper is configured but this position may not execute it:
    /// `prefetchApiKeyFromApiKeyHelperIfSafe`'s project/local + no-trust skip
    /// (`auth.ts:595-607`). Legacy is silent here — the prefetch just returns —
    /// so this arm must not be reported as a failure.
    Gated,
    /// The helper ran and answered with a value.
    Key(String),
    /// The helper ran and failed. The string is legacy's own message body —
    /// `apiKeyHelper failed: <detail>` (`auth.ts:517-524`) — which the caller
    /// surfaces and then treats as "no key", matching legacy's downstream
    /// behaviour for a cold, errored helper.
    Failed(String),
}

/// The credential chain's `apiKeyHelper` source.
///
/// Legacy resolves the request credential in three places that the port folds
/// into one (`config::Settings::load` is simultaneously startup —
/// `setup.ts:380` — and the client build whose credential feeds the first
/// request — `client.ts:319-321`, `:352-362`), so this consults BOTH of
/// legacy's trust rules and requires both: [`api_key_helper_gate::prefetch_may_run`]
/// (the strict one, no non-interactive escape) and the executor's own
/// [`ApiKeyHelperGate`] at the spawn. Why the stricter rule is the one that
/// binds at a single-site port is argued in that module's header; the
/// observable consequence is that a `projectSettings`/`localSettings` helper
/// does not run in a never-trusted directory even under `-p`, where legacy's
/// executor would have allowed it.
///
/// The helper's failure sentinel (`Some(" ")`, `auth.ts:533`) is deliberately
/// not returned as [`ApiKeyHelperCredential::Key`]: the sentinel is legacy's
/// internal "don't fall back to OAuth" marker, not a credential, and this
/// port's OAuth fallback lives in the same chain that calls here. A failure
/// therefore arrives as [`ApiKeyHelperCredential::Failed`], which the caller
/// turns into a startup error — the loud, fail-closed equivalent.
pub fn api_key_helper_credential(
    bare: bool,
    is_non_interactive: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> ApiKeyHelperCredential {
    use api_key_helper_gate::{persisted_trust_state, prefetch_may_run};
    let Some(helper) = resolve_api_key_helper(bare, paths, enabled, policy) else {
        return ApiKeyHelperCredential::NotConfigured;
    };
    let trust = persisted_trust_state(paths);
    let gate = api_key_helper_gate::ExecutorGate { trust };
    let request = ApiKeyHelperRequest {
        provenance: helper.provenance,
        is_non_interactive,
    };
    // The intersection of legacy's two rules — see [`api_key_helper_gate`].
    if !prefetch_may_run(helper.provenance, &trust) || !gate.may_execute(request) {
        return ApiKeyHelperCredential::Gated;
    }
    match get_api_key_from_resolved_helper(
        &helper,
        is_non_interactive,
        &RealApiKeyHelperRunner,
        &gate,
        helper_now_ms(),
    ) {
        Ok(None) => ApiKeyHelperCredential::NotConfigured,
        Ok(Some(value)) => ApiKeyHelperCredential::Key(value),
        Err(error) => ApiKeyHelperCredential::Failed(format!("apiKeyHelper failed: {error}")),
    }
}

/// `Date.now()` for the helper cache's TTL arithmetic.
fn helper_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// legacy force-casts into the system/init message (`src/utils/messages/
/// systemInit.ts:72`): `CODENESS_API_KEY | apiKeyHelper | /login managed key |
/// none`. It is disjoint from the SDK's zod enum; the four strings here are the
/// spec for the wire value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnthropicApiKey {
    /// The resolved key. `None` when legacy would carry a key Rust cannot
    /// honestly observe — see the branch notes on
    /// [`anthropic_api_key_with_source`].
    pub key: Option<String>,
    /// One of the four runtime source strings above.
    pub source: &'static str,
}

/// Port of legacy `getAnthropicApiKeyWithSource`
/// (`src/utils/auth.ts:227-352`), covering the branches this tree can honestly
/// observe on a Windows host. Ordering is legacy's:
///
/// 1. **bare** (`:236-249`, checked FIRST): `CODENESS_API_KEY` env → configured
///    `apiKeyHelper` (flag-settings source only) → `none`. Never touches the
///    credential stores.
/// 2. `preferThirdPartyAuthentication` (`:262-267`; `bootstrap/state.ts:1234-
///    1237` = non-interactive && not `claude-vscode`, passed in by the caller):
///    env/custom-store key wins outright. The env half reads
///    `CODENESS_API_KEY`, matching the transport's product-specific key.
/// 3. CI-or-test (`:269-301`): with no `CODENESS_API_KEY` and no OAuth env token
///    authentication **throws** `CODENESS_API_KEY or CLAUDE_CODE_OAUTH_TOKEN env var is
///    required`; this port returns that `Err` verbatim. An env key resolves to
///    `CODENESS_API_KEY`; an OAuth-token-only session resolves to `none` (this
///    function returns API keys only).
/// 4. env/custom-store key that the user approved (`:303-313`, checked via the
///    `customApiKeyResponses.approved` list in the legacy global config —
///    `config::get_custom_api_key_status`, config.rs:4110) → `CODENESS_API_KEY`.
/// 5. `apiKeyHelper` configured (`:325-341`) → source `apiKeyHelper`.
/// 6. `primaryApiKey` in the legacy global config (`:343-346` via
///    `getApiKeyFromConfigOrMacOSKeychain`, auth.ts:1054-1089) →
///    `/login managed key`.
/// 7. `none`.
///
/// Recorded divergences (branches with no Rust equivalent — never invented):
/// - File-descriptor keys (`getApiKeyFromFileDescriptor`,
///   `src/utils/authFileDescriptor.ts:188-196`, used at `auth.ts:271,316`):
///   POSIX fd plumbing plus a well-known CCR path; absent here, so those
///   branches behave exactly like "no fd key", which is what they compute on a
///   host without one.
/// - Homespace (`isRunningOnHomespace`, `envUtils.ts:118-123`) is observable and
///   IS ported: `USER_TYPE=ant` + `COO_RUNNING_ON_HOMESPACE` truthy suppresses
///   the `CODENESS_API_KEY` env read (`auth.ts:253-255`).
/// - The macOS keychain half of `getApiKeyFromConfigOrMacOSKeychain` does not
///   apply to this host and is not ported; the config-store half (`primaryApiKey`)
///   is, which is what the function returns on non-darwin platforms anyway.
/// - `apiKeyHelper` provenance reports `key: None`: legacy's sync
///   `getApiKeyFromApiKeyHelperCached()` (`auth.ts:333-340`) reads a cache this
///   tree never populates (no helper subprocess execution exists in Rust), so
///   "cold cache → null key, source `apiKeyHelper`" is precisely what legacy
///   computes in the same state — and callers needing a real key must await the
///   helper there too.
/// - In the CI/test branch `getGlobalConfig()` returns a test fixture under
///   `NODE_ENV=test` (config.ts:1082-1084); this port always reads the on-disk
///   documents. The observable difference is limited to the approval list and
///   `primaryApiKey` inside a legacy test harness.
/// - The policy layer of the non-bare `apiKeyHelper` read covers only the
///   on-disk managed-settings chain (`config::policy_settings_with_errors`'s
///   file step); remote/MDM/HKCU caches fetched by other subsystems are not
///   re-consulted here.
///
/// `paths` is the settings-chain path set (`config::SettingsPaths`), injectable
/// so tests never touch the real home directory.
pub fn anthropic_api_key_with_source(
    bare: bool,
    prefer_third_party: bool,
    paths: &crate::config::SettingsPaths,
) -> Result<AnthropicApiKey> {
    use crate::config::{
        CustomApiKeyStatus, PolicySources, SettingSource, enabled_setting_sources,
        get_custom_api_key_status, load_settings_with_errors, settings_for_source,
    };
    let none = || AnthropicApiKey {
        key: None,
        source: "none",
    };

    // 1. Bare mode short-circuit (auth.ts:236-249). In bare mode the
    //    `apiKeyHelper` comes ONLY from the `--settings` flag source
    //    (`getConfiguredApiKeyHelper`, auth.ts:359-365).
    if bare {
        if let Some(key) = js_truthy_env("CODENESS_API_KEY") {
            return Ok(AnthropicApiKey {
                key: Some(key),
                source: "CODENESS_API_KEY",
            });
        }
        let flag_settings =
            settings_for_source(paths, SettingSource::Flag, &PolicySources::default());
        if flag_settings
            .as_ref()
            .and_then(|settings| settings.get("apiKeyHelper"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.is_empty())
        {
            // `auth.ts:240-247`: bare mode reports source `apiKeyHelper` and
            // hands back the SYNC CACHE value — never a spawn, never a block.
            // Cold (`None`) is legacy's cold cache; this port's cache is warmed
            // by `api_key_helper_credential` during `Settings::load`, which
            // runs before any caller of this function.
            return Ok(AnthropicApiKey {
                key: api_key_helper_cached_value(),
                source: "apiKeyHelper",
            });
        }
        return Ok(none());
    }

    // 2-4. Effective env/custom-store key with the homespace suppression and
    // the dual store read (auth.ts:251-258).
    let homespace = env::var("USER_TYPE").is_ok_and(|value| value == "ant")
        && crate::config::env_truthy("COO_RUNNING_ON_HOMESPACE");
    let api_key_env = if homespace {
        None
    } else {
        js_truthy_env("CODENESS_API_KEY")
    };
    // An explicitly set CodeNess key outranks a stored custom-endpoint key.
    let effective = api_key_env
        .clone()
        .or_else(|| custom_api_key_from_store(&paths.legacy_home));

    if prefer_third_party && effective.is_some() {
        return Ok(AnthropicApiKey {
            key: effective,
            source: "CODENESS_API_KEY",
        });
    }

    if crate::config::env_truthy("CI") || env::var("NODE_ENV").is_ok_and(|value| value == "test") {
        // The file-descriptor read (auth.ts:271) has no Rust equivalent — see
        // the divergence note above. Legacy's throw condition is gated on
        // `apiKeyEnv`, NOT the effective key (auth.ts:279-287): a persisted
        // custom key alone does not satisfy it.
        let oauth_present = js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN").is_some()
            || js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR").is_some();
        if api_key_env.is_none() && !oauth_present {
            bail!(
                "Authentication required: set CODENESS_API_KEY or CLAUDE_CODE_OAUTH_TOKEN environment variable, or run 'codeness auth login' to authenticate"
            );
        }
        if let Some(key) = effective {
            return Ok(AnthropicApiKey {
                key: Some(key),
                source: "CODENESS_API_KEY",
            });
        }
        // OAuth token present but this function returns API keys only
        // (auth.ts:296-300).
        return Ok(none());
    }

    let global_config = read_json_file(&paths.legacy_global_config_file())
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    if let Some(key) = &effective {
        // 4. Approved env/custom key (auth.ts:303-313).
        let status = get_custom_api_key_status(&global_config, &normalize_api_key_for_config(key));
        if status == CustomApiKeyStatus::Approved {
            return Ok(AnthropicApiKey {
                key: Some(key.clone()),
                source: "CODENESS_API_KEY",
            });
        }
    }

    // 5. apiKeyHelper configured (auth.ts:324-341). The merged settings chain
    // stands in for legacy's `getSettings_DEPRECATED()` (auth.ts:363-364).
    let merged = load_settings_with_errors(
        paths,
        &enabled_setting_sources(),
        &PolicySources::default(),
        None,
    )
    .settings;
    if merged
        .get("apiKeyHelper")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| !value.is_empty())
    {
        // `auth.ts:337-340`: source `apiKeyHelper` wins over the keychain and
        // the managed key, and the VALUE comes from the sync cache — which is
        // `None` while cold, precisely what legacy returns there.
        return Ok(AnthropicApiKey {
            key: api_key_helper_cached_value(),
            source: "apiKeyHelper",
        });
    }

    // 6. /login managed key. Old plaintext values are migrated on use; a
    // malformed/undecryptable envelope is an explicit error, never a fallback.
    if let Some(key) = credential_document::decode_managed_key(global_config.get("primaryApiKey"))?
    {
        if global_config
            .get("primaryApiKey")
            .is_some_and(serde_json::Value::is_string)
        {
            migrate_plaintext_managed_key(&key, paths)?;
        }
        return Ok(AnthropicApiKey {
            key: Some(key.into_string_unprotected()),
            source: "/login managed key",
        });
    }

    // 7. none (auth.ts:348-351).
    Ok(none())
}

// ---------------------------------------------------------------------------
// `codeness auth <verb>` — the commander 13.1.0 verb surface
//
// Everything in this region decides the bytes on stdout/stderr and the exit code
// for the `auth` command tree legacy builds at `src/main.tsx:4106-4141`. None of
// it touches what a verb DOES: a parsed invocation hands its tail to the
// existing `status_command`/`login_command`/`logout_command` bodies unchanged.
//
// It is a port of commander's `_parseCommand` + `parseOptions` +
// `_dispatchHelpCommand` + `_dispatchSubcommand` as applied to those three
// declarations, and every rule below is pinned by a case in
// `.loop/r53-auth-salvage/legacy-auth-probe*.txt`. Three rules are load-bearing
// and none of them is the obvious one:
//
// 1. `-h`/`--help` is NOT a registered option. `helpOption('-h, --help', …)`
//    (`src/main.tsx:977`) exists so the flag can be LISTED in help and SCANNED
//    for after parsing (`_outputHelpIfRequested` reads the tokens the option
//    scanner rejected). It never consumes a token, so it is invisible to a
//    value-taking option: `auth login --email -h` takes `-h` as the address and
//    RUNS the action. And `auth status --h` gets NO suggestion — but not for the
//    reason it looks like: `--h` strips to `h`, whose distance to `help` is 3
//    over a length of 4, so similarity 0.25 fails the `> 0.4` gate. The
//    `candidate.length <= 1` rule is a DIFFERENT gate; it skips short
//    CANDIDATES and says nothing about a short word.
// 2. The missing-value error fires DURING the scan, so it outranks help; the
//    help scan runs after it. Hence `auth login -h --email` →
//    `error: option '--email <email>' argument missing` while
//    `auth login --help --bogus` → login's help.
// 3. `auth` INHERITS `_enablePositionalOptions` from the program
//    (`copyInheritedSettings`, `command.js:98`; program sets it at
//    `main.tsx:908`), and that flag changes what the `help [command]` break
//    collects: it pushes the WHOLE tail into operands, not just the help
//    command's own argument. That single fact is why `auth help --help` prints
//    parent help on STDERR with rc 1 (`--help` is now an operand, so the scan
//    has nothing left to find, and `_dispatchHelpCommand` falls through to
//    `_dispatchSubcommand("--help")`, whose `if (!subCommand)` guard errors)
//    while `auth badverb --help` prints the same 338 bytes on STDOUT with rc 0
//    (`badverb` is not `help`, so the scan still sees `--help`). Both orders are
//    recorded in the probes; this implements the observed one, it does not
//    "fix" it.
// ---------------------------------------------------------------------------

/// The program token commander puts in front of every usage line. Legacy's is
/// `codeness-legacy` (`src/main.tsx:974`); this CLI's is `codeness`, and that
/// substitution is the ONLY byte difference allowed against the probe corpus.
pub const AUTH_PROGRAM_NAME: &str = "codeness";

/// `Help.minWidthToWrap` (`help.js:15`) — below this width a description is left
/// unwrapped.
const COMMANDER_MIN_WIDTH_TO_WRAP: usize = 40;

/// The option commander registers on EVERY command without being asked, and the
/// description legacy overrode at `src/main.tsx:977`. The override is why the
/// `Options:` listings say "Display help for command" (capital D) while the
/// `Commands:` listing still says "display help for command" (lowercase): the
/// implicit `help [command]` command carries commander's own default text and is
/// not affected by `helpOption()`. Both spellings appear in the probes.
const AUTH_HELP_TERM: &str = "-h, --help";
/// The same flag as [`AUTH_HELP_TERM`] spelled the way `visibleOptions` hands it
/// to `unknownOption`: `option.long`, dashes included.
const AUTH_HELP_LONG: &str = "--help";
const AUTH_HELP_DESCRIPTION: &str = "Display help for command";
const AUTH_HELP_COMMAND_DESCRIPTION: &str = "display help for command";

/// Whether an option takes a value. No `auth` option declared by legacy is
/// variadic or carries a default, so those arms of commander's option model stay
/// absent here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthFlagKind {
    Bool,
    Value,
}

/// One declared `.option()` / `.addOption()` of one `auth` verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthFlagSpec {
    /// `email` for `--email <email>` — the long name minus its dashes, which is
    /// both what `createSortedHelpConfig` sorts on (`src/main.tsx:900`) and what
    /// `suggestSimilar` compares once it strips `--`.
    pub long: &'static str,
    pub kind: AuthFlagKind,
    pub value_name: Option<&'static str>,
    pub description: &'static str,
}

/// Fork-only `auth login` options: PARSED and accepted, absent from the
/// `--help` listing, and not `suggestSimilar` candidates.
///
/// This mirrors commander's `.hideHelp()`, where `visibleOptions` drops hidden
/// options from the listing and from `unknownOption`'s candidate pool while
/// `parseOptions` still accepts them, and `subcommandTerm`'s ` [options]` suffix
/// is gated on the RAW option count (`help.js:162-173`, `:196-215`). So adding
/// these three changes NEITHER the 400-byte `auth login --help` bytes NOR any
/// other measured listing, while the capability keeps working.
///
/// Why a set rather than a per-literal `hidden` flag: legacy's declaration
/// (`src/main.tsx:4107-4111`) contains none of these, and an earlier commit here
/// refused them outright — which broke this CLI's own documented headless login
/// (README's `auth login --refresh-token`) and the action bodies below. Naming
/// the fork's additions in ONE place keeps the table above verbatim legacy and
/// makes the deviation something a reader meets once, with its reason.
pub const AUTH_HIDDEN_LOGIN_FLAGS: &[&str] = &["manual", "authorization-code", "refresh-token"];

impl AuthFlagSpec {
    /// `optionTerm` (`help.js:182`) — the padded column in `--help`, and the
    /// string commander quotes in "argument missing":
    /// `error: option '--email <email>' argument missing`.
    pub fn spec_label(&self) -> String {
        match (self.kind, self.value_name) {
            (AuthFlagKind::Value, Some(value_name)) => {
                format!("--{} <{}>", self.long, value_name)
            }
            _ => format!("--{}", self.long),
        }
    }

    /// `getOptionSortKey`: the long name without its dashes. Every `auth` option
    /// is long-only, so there is no short-flag arm to honour.
    pub fn sort_key(&self) -> &'static str {
        self.long
    }

    /// Whether this option is one of the fork's hidden additions (see
    /// [`AUTH_HIDDEN_LOGIN_FLAGS`]). Only `login` declares any, so membership is
    /// a plain test rather than a per-verb table.
    pub fn hidden(&self) -> bool {
        AUTH_HIDDEN_LOGIN_FLAGS.contains(&self.long)
    }
}

/// One `auth` subcommand, as `auth.command('…')` declared it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthVerbSpec {
    pub name: &'static str,
    pub description: &'static str,
    /// Declaration order, which is NOT help order: `configureHelp` sorts the
    /// listing by long name, so `login` prints `--claudeai` first despite being
    /// declared last (`src/main.tsx:4107-4111`).
    pub flags: &'static [AuthFlagSpec],
}

impl AuthVerbSpec {
    pub fn find(name: &str) -> Option<&'static AuthVerbSpec> {
        AUTH_VERBS.iter().find(|verb| verb.name == name)
    }

    /// The long flags `unknownOption` would offer (`command.js:2075-2093`),
    /// spelled exactly as commander spells them: `option.long`, WITH the `--`.
    /// `suggestSimilar` strips two characters from BOTH the word and every
    /// candidate, so handing it bare names makes it chop real letters off the
    /// candidates — measured against the module, `--consol` against
    /// `["console", …]` answers `(Did you mean --nsole?)`, and against
    /// `["--console", …]` the correct `(Did you mean --console?)`.
    ///
    /// Sorted by long name, because `visibleOptions` sorts when `sortOptions` is
    /// on and the candidate ORDER decides which option wins an equal distance.
    /// The ancestor walk adds nothing: it stops at the first
    /// `_enablePositionalOptions` command, and `auth` inherits that flag from the
    /// program, so the program's ~60 global options are never offered. That
    /// cutoff is also what makes `auth --verbose` an unknown option at all.
    fn suggestion_candidates(&self) -> Vec<String> {
        // The same visible-only pool as the listing: `auth login --manu` must not
        // be steered at a flag the help text hides.
        let mut candidates: Vec<String> = self
            .flags
            .iter()
            .filter(|flag| !flag.hidden())
            .map(|flag| format!("--{}", flag.long))
            .collect();
        candidates.push(AUTH_HELP_LONG.to_owned());
        candidates.sort_by(|left, right| locale_compare(left, right));
        candidates
    }

    /// `commandUsage` (`help.js:276-292`) prepends every ancestor name, which is
    /// why the verb help reads `auth login`, not `login`.
    pub fn usage_line(&self, program: &str) -> String {
        format!("{program} auth {} [options]", self.name)
    }

    /// `<verb> --help` / `auth help <verb>`: usage, description, then the
    /// options sorted by long name with the implicit `-h, --help` mixed into
    /// that order — first for `status` and `logout` ("help" < "json"), fourth
    /// for `login`.
    pub fn help_text(&self, program: &str) -> String {
        let mut options: Vec<AuthHelpItem> = self
            .flags
            .iter()
            // `visibleOptions` (`help.js:196-215`): hidden options are parsed but
            // never listed.
            .filter(|flag| !flag.hidden())
            .map(|flag| AuthHelpItem {
                term: flag.spec_label(),
                description: flag.description,
                sort_key: flag.sort_key().to_owned(),
            })
            .collect();
        options.push(AuthHelpItem {
            term: AUTH_HELP_TERM.to_owned(),
            description: AUTH_HELP_DESCRIPTION,
            sort_key: "help".to_owned(),
        });
        options.sort_by(|left, right| locale_compare(&left.sort_key, &right.sort_key));
        auth_render_help(&self.usage_line(program), self.description, &options, &[])
    }
}

/// `program.command('auth').description('Manage authentication')` and its three
/// verbs (`src/main.tsx:4106-4141`).
///
/// Kept in DECLARATION order (login, status, logout) because that is the order
/// commander holds them in, and `unknownOption`'s candidate list is built in
/// that order — which decides WHICH option wins a distance tie. The sorted
/// `Commands:` listing is unaffected, since sorting happens in the renderer.
pub const AUTH_VERBS: &[AuthVerbSpec] = &[
    AuthVerbSpec {
        name: "login",
        description: "Sign in to your Anthropic account",
        flags: &[
            AuthFlagSpec {
                long: "email",
                kind: AuthFlagKind::Value,
                value_name: Some("email"),
                description: "Pre-populate email address on the login page",
            },
            AuthFlagSpec {
                long: "sso",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Force SSO login flow",
            },
            AuthFlagSpec {
                long: "console",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Use Anthropic Console (API usage billing) instead of Claude subscription",
            },
            AuthFlagSpec {
                long: "claudeai",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Use Claude subscription (default)",
            },
            // Fork-only and hidden — see [`AUTH_HIDDEN_LOGIN_FLAGS`] for why they
            // are here at all. They cannot affect any measured byte: the listing
            // and the suggestion pool both filter them, and ` [options]` in the
            // usage line is unconditional here.
            AuthFlagSpec {
                long: "manual",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Capture the OAuth code manually instead of opening a browser",
            },
            AuthFlagSpec {
                long: "authorization-code",
                kind: AuthFlagKind::Value,
                value_name: Some("CODE"),
                description: "Exchange a pasted OAuth authorization code",
            },
            AuthFlagSpec {
                long: "refresh-token",
                kind: AuthFlagKind::Value,
                value_name: Some("TOKEN"),
                description: "Exchange an OAuth refresh token headlessly",
            },
        ],
    },
    AuthVerbSpec {
        name: "status",
        description: "Show authentication status",
        flags: &[
            AuthFlagSpec {
                long: "json",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Output as JSON (default)",
            },
            AuthFlagSpec {
                long: "text",
                kind: AuthFlagKind::Bool,
                value_name: None,
                description: "Output as human-readable text",
            },
        ],
    },
    AuthVerbSpec {
        name: "logout",
        description: "Log out from your Anthropic account",
        flags: &[],
    },
];

/// `auth`'s own listing: the single inherited `-h, --help` option row and the
/// four `Commands:` rows (the implicit `help [command]` included, sorted first).
///
/// `logout`'s row has no ` [options]` tail because `subcommandTerm` appends that
/// only when the command declares an option (`help.js:162-173`), and `logout`
/// declares none — the `-h, --help` it accepts is the implicit one and is
/// explicitly excluded from that check.
pub fn auth_parent_help(program: &str) -> String {
    let options = vec![AuthHelpItem {
        term: AUTH_HELP_TERM.to_owned(),
        description: AUTH_HELP_DESCRIPTION,
        sort_key: "help".to_owned(),
    }];
    let mut commands: Vec<AuthHelpItem> = AUTH_VERBS
        .iter()
        .map(|verb| AuthHelpItem {
            term: format!(
                "{}{}",
                verb.name,
                if verb.flags.is_empty() {
                    ""
                } else {
                    " [options]"
                }
            ),
            description: verb.description,
            sort_key: verb.name.to_owned(),
        })
        .collect();
    commands.push(AuthHelpItem {
        term: "help [command]".to_owned(),
        description: AUTH_HELP_COMMAND_DESCRIPTION,
        sort_key: "help".to_owned(),
    });
    commands.sort_by(|left, right| locale_compare(&left.sort_key, &right.sort_key));
    auth_render_help(
        &format!("{program} auth [options] [command]"),
        "Manage authentication",
        &options,
        &commands,
    )
}

/// One row of a help listing. `sort_key` rides alongside the term because
/// commander sorts on the option/command NAME, not on the rendered term.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuthHelpItem {
    term: String,
    description: &'static str,
    sort_key: String,
}

/// `Help.formatHelp` (`help.js:400-489`): `Usage:` line, blank, description
/// wrapped to 80, blank, then each non-empty section followed by a blank line.
/// The sections join with `\n`, so a listing ends in exactly one newline.
///
/// `padWidth` is the widest term across BOTH sections (`help.js:580-587`), which
/// is why the parent listing's option row is padded to 20 — the width of
/// `status [options]` — and not to the width of its only option term.
fn auth_render_help(
    usage: &str,
    description: &str,
    options: &[AuthHelpItem],
    commands: &[AuthHelpItem],
) -> String {
    let pad_width = options
        .iter()
        .chain(commands)
        .map(|item| item.term.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<String> = vec![format!("Usage: {usage}"), String::new()];
    if !description.is_empty() {
        lines.push(crate::mcp::box_wrap(description, 80));
        lines.push(String::new());
    }
    for (title, items) in [("Options:", options), ("Commands:", commands)] {
        if items.is_empty() {
            continue;
        }
        lines.push(title.to_owned());
        lines.extend(items.iter().map(|item| auth_format_item(item, pad_width)));
        lines.push(String::new());
    }
    lines.join("\n")
}

/// `Help.formatItem` (`help.js:611-645`) at `helpWidth` 80, with `itemIndent` and
/// `spacerWidth` both 2. Two spaces, the term padded to `padWidth`, two spaces,
/// then the description wrapped to `80 - padWidth - 4` with continuations
/// indented by `padWidth + 2` — the arithmetic that puts `login`'s wrapped
/// `subscription` at column 19 (padWidth 15 + 2 + 2).
fn auth_format_item(item: &AuthHelpItem, pad_width: usize) -> String {
    if item.description.is_empty() {
        return format!("  {}", item.term);
    }
    let padded = format!("{:<pad_width$}", item.term, pad_width = pad_width);
    let remaining = 80usize.saturating_sub(pad_width + 4);
    let body = if remaining < COMMANDER_MIN_WIDTH_TO_WRAP {
        item.description.to_owned()
    } else {
        crate::mcp::box_wrap(item.description, remaining)
            .replace('\n', &format!("\n{}", " ".repeat(pad_width + 2)))
    };
    format!("  {padded}  {}", body.replace('\n', "\n  "))
}

/// `String.prototype.localeCompare` for the names commander sorts on. Not a full
/// ICU collation and not claimed as one: every name here is lowercase ASCII,
/// where the two agree. This is the same helper the merged `mcp` port uses
/// (`rust/mcp.rs:10139`).
fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    left.cmp(right)
}

/// Why argv did not parse, carrying the exact bytes commander writes plus the
/// suggestion line it appends for a close misspelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthParseError {
    /// `error: unknown command 'logou'` + `(Did you mean logout?)`.
    UnknownCommand { name: String, suggestion: String },
    /// `error: unknown option '--te'` + `(Did you mean --text?)`. The WHOLE
    /// token, `=value` and all — `auth login --console=x` is reported as
    /// `--console=x`, not `--console`, because commander's `--flag=value` arm
    /// only applies to options that accept a value.
    UnknownOption { flag: String, suggestion: String },
    /// `error: option '--email <email>' argument missing`.
    MissingOptionArgument { spec: String },
    /// `error: too many arguments for 'status'. Expected 0 arguments but got 1.`
    TooManyArguments {
        verb: String,
        expected: usize,
        got: usize,
    },
}

impl AuthParseError {
    pub fn message(&self) -> String {
        match self {
            Self::UnknownCommand { name, suggestion } => {
                format!("error: unknown command '{name}'{suggestion}")
            }
            Self::UnknownOption { flag, suggestion } => {
                format!("error: unknown option '{flag}'{suggestion}")
            }
            Self::MissingOptionArgument { spec } => {
                format!("error: option '{spec}' argument missing")
            }
            Self::TooManyArguments {
                verb,
                expected,
                got,
            } => {
                let plural = if *expected == 1 { "" } else { "s" };
                format!(
                    "error: too many arguments for '{verb}'. Expected {expected} argument{plural} but got {got}."
                )
            }
        }
    }
}

/// What `auth` argv resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthVerb {
    /// Parent help on STDERR with rc 1. Reached three ways, all of which print
    /// the same bytes: `auth` with nothing to run (`_parseCommand`'s
    /// `args.length === 0` arm, which `auth --` also lands on because the
    /// separator is dropped), `auth status extra` style dispatch where
    /// `_dispatchSubcommand` cannot find the named command, and
    /// `auth help <not-a-verb>` via the same guard.
    NoVerb,
    /// Parent help (`None`) or one verb's help (`Some`), STDOUT, rc 0.
    Help(Option<&'static str>),
    /// A verb whose action handler runs.
    Invoke(AuthInvocation),
}

/// A parsed verb invocation. Option VALUES are not carried: the action bodies
/// still scan the tail themselves, exactly as they did before this parser
/// existed. `raw` is the verb's argv with the `--` separator removed, which is
/// what commander's action receives after `_processArguments`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthInvocation {
    pub verb: &'static str,
    pub raw: Vec<String>,
}

/// One command's option/operand split — commander's `parseOptions`
/// (`command.js:1732-1855`) under the two settings this tree actually runs with:
/// `_enablePositionalOptions` (inherited by `auth` from the program, and NOT by
/// the verbs, which `command.js:1339` re-derives per level) and a help flag that
/// is not a registered option.
///
/// `positional_options` is true only at the `auth` level, where a first-position
/// token naming a subcommand or the implicit `help` ends this command's parsing
/// and hands the rest down. A verb level passes false and gets no such break,
/// which is why `auth status --json extra` keeps both tokens.
///
/// Returns `(operands, unknown)`. A value taken by an option is bound to that
/// option and joins NEITHER list — commander hands it to the option listener —
/// which is why `auth login --email -h` runs the action instead of reporting an
/// excess argument: `-h` became the email address and is no longer a positional.
/// A missing option value is encoded in the unknown list behind
/// [`MISSING_VALUE_PREFIX`] rather than returned as an error, so both levels can
/// share this function; the caller turns it back.
fn auth_parse_options(
    argv: &[String],
    verb: Option<&AuthVerbSpec>,
    positional_options: bool,
) -> (Vec<String>, Vec<String>) {
    let mut operands: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut queue: std::collections::VecDeque<&String> = argv.iter().collect();
    while let Some(token) = queue.pop_front() {
        // `arg === '--'`: the literal is kept only if `dest` already switched to
        // the unknown list; otherwise it is dropped and everything after it is
        // an operand. So `auth status -- extra` counts ONE excess argument while
        // `auth --` leaves nothing at all.
        if token == "--" {
            if !unknown.is_empty() {
                unknown.push(token.clone());
                unknown.extend(queue.drain(..).cloned());
            } else {
                operands.extend(queue.drain(..).cloned());
            }
            break;
        }
        // `maybeOption`: longer than one char and starts with `-`. A bare `-` is
        // therefore an operand, not an option.
        if token.len() > 1 && token.starts_with('-') {
            if let Some(spec) = verb.and_then(|verb| find_auth_flag(verb, token)) {
                if spec.kind == AuthFlagKind::Bool {
                    continue;
                }
                // A value-taking option eats whatever is next, INCLUDING `-h` or
                // `--help`: `auth login --email -h` runs the action. That is the
                // whole reason the help flag being unregistered matters.
                //
                // Commander does NOT push that value into `operands` — it calls
                // `this.emit('option:email', value)` and the token is bound to
                // the option, so it is invisible to `_processArguments`'
                // excess-argument count. This parser keeps the same shape: it
                // drops the value here and lets the verb's ACTION re-scan the
                // raw tail for it, which is what `login_command` already does.
                // Recording it twice is what would make `login --email x`
                // wrongly report one too many arguments.
                match queue.pop_front() {
                    Some(_) => {}
                    None => {
                        unknown.push(format!("{MISSING_VALUE_PREFIX}{}", spec.spec_label()));
                        break;
                    }
                }
                continue;
            }
            // `--flag=value` binds ONLY for an option that accepts a value
            // (`command.js:1800-1808`). `--text=x` and `--console=x` fail that
            // test and fall through to be reported whole, `=value` and all.
            if token.starts_with("--") && token.contains('=') {
                let head = token.split('=').next().unwrap_or(token);
                if let Some(spec) = verb.and_then(|spec| find_auth_flag(spec, head)) {
                    if spec.kind == AuthFlagKind::Value {
                        continue;
                    }
                }
            }
            unknown.push(token.clone());
            continue;
        }
        // A plain token. At a `positionalOptions` level, the first one that names
        // a subcommand breaks here. Two differences from the non-positional arm
        // in commander, both observable: the break pushes the ENTIRE remaining
        // argv into operands (not "operand plus unknown"), and the `_defaultCommandName`
        // arm is skipped because no `auth` command declares one.
        if positional_options
            && operands.is_empty()
            && unknown.is_empty()
            && verb.is_none()
            && (AuthVerbSpec::find(token).is_some() || token == "help")
        {
            operands.push(token.clone());
            operands.extend(queue.drain(..).cloned());
            break;
        }
        if unknown.is_empty() {
            operands.push(token.clone());
        } else {
            // Once one option is unrecognised, `dest` has switched: every later
            // token joins the unknown list, which is why the token named by the
            // error is always the FIRST bad one and why `auth --bogus badverb`
            // reports the option while `auth badverb --bogus` reports the
            // command.
            unknown.push(token.clone());
        }
    }
    (operands, unknown)
}

/// Marker for "a value-taking option was last in argv with no value", carried in
/// the unknown list because [`auth_parse_options`] returns a pair rather than a
/// `Result`. NUL cannot appear in argv, so no real token can collide with it.
const MISSING_VALUE_PREFIX: &str = "\u{0}";

/// The declared option a token names. The implicit `-h`/`--help` is deliberately
/// NOT here — see the region note — and no `=value` suffix is stripped, because
/// `_findOption(arg)` is called with the raw token; the `=` form is a separate
/// arm in [`auth_parse_options`].
fn find_auth_flag<'a>(spec: &'a AuthVerbSpec, token: &str) -> Option<&'a AuthFlagSpec> {
    // `_findOption` matches on the raw token; `--` alone matches nothing because
    // no option's long is the empty string. The `=` form never reaches here.
    let long = token.strip_prefix("--")?;
    if long.contains('=') {
        return None;
    }
    spec.flags.iter().find(|flag| flag.long == long)
}

/// Parse `auth` argv (after the `auth` token itself) the way commander's
/// `_parseCommand` does, in commander's order.
pub fn parse_auth_args(argv: &[String]) -> Result<AuthVerb, AuthParseError> {
    let (operands, unknown) = auth_parse_options(argv, None, true);

    // `if (operands && this._findCommand(operands[0]))` — a registered verb wins
    // outright and the rest of this function is never reached.
    if let Some(head) = operands.first() {
        if let Some(verb) = AuthVerbSpec::find(head) {
            let tail: Vec<String> = operands[1..]
                .iter()
                .chain(unknown.iter())
                .cloned()
                .collect();
            return parse_auth_verb(verb, &tail);
        }
    }

    // `if (this._getHelpCommand() && operands[0] === help.name())` →
    // `_dispatchHelpCommand(operands[1])`. BEFORE the help-flag scan, which is
    // finding (3) in the region note.
    if operands.first().map(String::as_str) == Some("help") {
        // `_dispatchHelpCommand(operands[1])`.
        let target = operands.get(1);
        return Ok(match target {
            // `!subcommandName`, i.e. `auth help` and `auth help ''`. Commander
            // calls `this.help()` — which EXITS rc 0 — so the rest of that
            // branch never runs.
            None => AuthVerb::Help(None),
            Some(name) if name.is_empty() => AuthVerb::Help(None),
            Some(target) => match AuthVerbSpec::find(target) {
                // `subCommand && !subCommand._executableHandler` →
                // `subCommand.help()`, again rc 0 on stdout.
                Some(verb) => AuthVerb::Help(Some(verb.name)),
                // Falls through to `_dispatchSubcommand(target, [], ['--help'])`,
                // whose `if (!subCommand)` guard prints help to the ERROR stream
                // and exits 1. `auth help --help`, `auth help badverb`,
                // `auth help help`, `auth help help extra` — all 338B on stderr.
                None => AuthVerb::NoVerb,
            },
        });
    }

    // `_outputHelpIfRequested(parsed.unknown)` — the ONLY place a help flag is
    // recognised, and it reads `parsed.unknown`, not `this.args`. So a `--help`
    // that the break above moved into operands is invisible here.
    if unknown
        .iter()
        .any(|token| token == "-h" || token == "--help")
    {
        return Ok(AuthVerb::Help(None));
    }

    // No `_actionHandler` on `auth`, so with nothing left to run commander prints
    // help and exits 1.
    if operands.is_empty() && unknown.is_empty() {
        return Ok(AuthVerb::NoVerb);
    }

    // A leftover operand beats a leftover option: with subcommands registered and
    // no handler here, `_parseCommand` reaches `unknownCommand()` without ever
    // calling `checkForUnknownOptions()` (`command.js:1600-1612`).
    if let Some(head) = operands.first() {
        let candidates: Vec<&str> = AUTH_VERBS
            .iter()
            .map(|verb| verb.name)
            .chain(std::iter::once("help"))
            .collect();
        return Err(AuthParseError::UnknownCommand {
            name: head.clone(),
            suggestion: suggest_similar(head, &candidates),
        });
    }

    // Options only, and no verb was named.
    let head = unknown
        .first()
        .unwrap_or_else(|| unreachable!("operands and unknown were both empty above"));
    if let Some(spec) = head.strip_prefix(MISSING_VALUE_PREFIX) {
        return Err(AuthParseError::MissingOptionArgument {
            spec: spec.to_owned(),
        });
    }
    Err(AuthParseError::UnknownOption {
        flag: head.clone(),
        // `auth` declares no options of its own, so the implicit `--help` is the
        // only candidate: `auth --hepl` suggests it, `auth --status` does not.
        suggestion: suggest_similar(head, &[AUTH_HELP_LONG]),
    })
}

/// Parse one verb's own argv. `_dispatchSubcommand` hands the verb
/// `operands.slice(1)` plus the parent's `unknown`, in that order, and a verb is
/// NOT a `positionalOptions` level (no verb declares subcommands or a help
/// command of its own), so no break can happen inside it.
fn parse_auth_verb(
    verb: &'static AuthVerbSpec,
    tail: &[String],
) -> Result<AuthVerb, AuthParseError> {
    let (operands, unknown) = auth_parse_options(tail, Some(verb), false);

    // Order within the verb, all three measured:
    //   missing value  → fires during the scan, so `login -h --email` errors
    //                    rather than printing help;
    //   help           → `_outputHelpIfRequested` runs before `checkForUnknownOptions`,
    //                    so `login --help --bogus` prints help;
    //   unknown option → `_processArguments` (excess arguments) runs AFTER it, so
    //                    `status --te extra` names the option;
    //   excess argument → last.
    for token in &unknown {
        if let Some(spec) = token.strip_prefix(MISSING_VALUE_PREFIX) {
            return Err(AuthParseError::MissingOptionArgument {
                spec: spec.to_owned(),
            });
        }
    }
    if unknown
        .iter()
        .any(|token| token == "-h" || token == "--help")
    {
        return Ok(AuthVerb::Help(Some(verb.name)));
    }
    if let Some(first) = unknown.first() {
        let candidates = verb.suggestion_candidates();
        let candidates: Vec<&str> = candidates.iter().map(String::as_str).collect();
        return Err(AuthParseError::UnknownOption {
            flag: first.clone(),
            suggestion: suggest_similar(first, &candidates),
        });
    }
    if !operands.is_empty() {
        return Err(AuthParseError::TooManyArguments {
            verb: verb.name.to_owned(),
            expected: 0,
            got: operands.len(),
        });
    }
    Ok(AuthVerb::Invoke(AuthInvocation {
        verb: verb.name,
        // The action receives the parsed tail without the separator. `--json`
        // and the like stay, because these bodies do their own scan.
        raw: tail
            .iter()
            .filter(|token| *token != "--")
            .cloned()
            .collect(),
    }))
}

/// `node_modules/commander/lib/suggestSimilar.js`, ported verbatim: optimal
/// string alignment (Damerau-Levenshtein where no substring is edited twice),
/// `maxDistance` 3, a strict `similarity > 0.4` gate, no guess of a
/// one-character CANDIDATE (`candidate.length <= 1` skips candidates, not the word),
/// `--` stripped from BOTH the word and the candidates for an option word,
/// `localeCompare` ordering, and the multi-tie `(Did you mean one of a, b?)`
/// form.
///
/// Both arms that look optional ARE ported, and stated honestly: the probe
/// corpus does NOT prove them. `.loop/suggest-arms.cjs` re-ran all 33
/// recorded (word, candidates) pairs with the length-gap early exit removed and
/// again with the transposition arm removed, and every one of the 33 answers is
/// unchanged either way — `hepl`/`help` is distance 1 with transposition and 2
/// without, and both clear the gate, so the suggestion text is identical. The
/// arms are kept because this is a port and inputs outside the corpus (a verb
/// list with two near-ties, a candidate 4+ characters longer) do reach them. So
/// `suggestion_table_matches_legacy_in_both_directions` proves the SELECTION
/// rules (the `> 0.4` gate, the `<= 1` skip, the `--` strip, the tie-drop) and
/// proves NOTHING about those two arms; do not read a green run as covering them.
///
/// The selection rules themselves are not a plain distance threshold, and the
/// corpus pins both directions: `log` gets `(Did you mean login?)` while `st`
/// gets nothing, though each looks like a short stem of a longer verb. `st`
/// loses on the gap — the early exit returns `max(2,6) = 6`, so similarity is
/// `(6-6)/6 = 0` — and with the exit removed it still loses at `(6-4)/6 = 0.33`.
/// `log`/`login` scores `(5-2)/5 = 0.6` and is offered.
pub fn suggest_similar(word: &str, candidates_in: &[&str]) -> String {
    if candidates_in.is_empty() {
        return String::new();
    }
    // `Array.from(new Set(candidates))` — duplicates dropped, order kept.
    let mut candidates: Vec<&str> = Vec::new();
    for candidate in candidates_in {
        if !candidates.contains(candidate) {
            candidates.push(candidate);
        }
    }

    let searching_options = word.starts_with("--");
    let mut word_chars: Vec<char> = word.chars().collect();
    let mut candidate_words: Vec<Vec<char>> = candidates
        .iter()
        .map(|candidate| candidate.chars().collect())
        .collect();
    if searching_options {
        // `word.slice(2)` and `candidate.slice(2)`. JS returns `''` when the
        // string is shorter than 2; a Rust `[2..]` slice PANICS instead. No
        // candidate `auth` can reach is that short today, but `suggest_similar`
        // is `pub`, and `skip(2)` is what makes this a port of `slice` rather
        // than a near-neighbour that crashes on a shape the original tolerates.
        word_chars = word_chars.iter().skip(2).copied().collect();
        for candidate in &mut candidate_words {
            *candidate = candidate.iter().skip(2).copied().collect();
        }
    }

    const MAX_DISTANCE: i64 = 3;
    const MIN_SIMILARITY: f64 = 0.4;
    let mut similar: Vec<Vec<char>> = Vec::new();
    let mut best_distance = MAX_DISTANCE;
    for candidate in &candidate_words {
        // `if (candidate.length <= 1) return;` — checked against the STRIPPED
        // candidate, so a one-letter option can never be suggested.
        if candidate.len() <= 1 {
            continue;
        }
        let distance = edit_distance(&word_chars, candidate, MAX_DISTANCE);
        let length = word_chars.len().max(candidate.len());
        let similarity = (length - distance as usize) as f64 / length as f64;
        if similarity > MIN_SIMILARITY {
            if distance < best_distance {
                // A better edit distance throws away every worse match.
                best_distance = distance;
                similar = vec![candidate.clone()];
            } else if distance == best_distance {
                similar.push(candidate.clone());
            }
        }
    }

    similar.sort_by(|left, right| {
        locale_compare(
            &left.iter().collect::<String>(),
            &right.iter().collect::<String>(),
        )
    });
    let similar: Vec<String> = similar
        .into_iter()
        .map(|candidate| {
            let text: String = candidate.into_iter().collect();
            if searching_options {
                format!("--{text}")
            } else {
                text
            }
        })
        .collect();

    match similar.len() {
        0 => String::new(),
        1 => format!("\n(Did you mean {}?)", similar[0]),
        _ => format!("\n(Did you mean one of {}?)", similar.join(", ")),
    }
}

/// `editDistance` (`suggestSimilar.js:3-46`) — the same matrix, the same
/// transposition arm, and the same early exit that returns the WORST case when
/// the lengths differ by more than `max_distance`.
fn edit_distance(a: &[char], b: &[char], max_distance: i64) -> i64 {
    if (a.len() as i64 - b.len() as i64).abs() > max_distance {
        return a.len().max(b.len()) as i64;
    }
    let mut d: Vec<Vec<i64>> = vec![vec![0i64; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate().take(a.len() + 1) {
        row[0] = i as i64; // pure deletions turn a into the empty string
    }
    for j in 0..=b.len() {
        d[0][j] = j as i64; // pure insertions turn the empty string into b
    }
    for j in 1..=b.len() {
        for i in 1..=a.len() {
            let cost = i64::from(a[i - 1] != b[j - 1]);
            let mut value = d[i - 1][j] + 1; // deletion
            value = value.min(d[i][j - 1] + 1); // insertion
            value = value.min(d[i - 1][j - 1] + cost); // substitution
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = value.min(d[i - 2][j - 2] + 1); // transposition
            }
            d[i][j] = value;
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
mod api_key_helper_snapshot_tests {
    use super::{
        AllowAllHelperExecution, ApiKeyHelperGate, ApiKeyHelperProvenance, ApiKeyHelperRequest,
        ApiKeyHelperRun, ApiKeyHelperRunner, ResolvedApiKeyHelper, clear_api_key_helper_cache,
        get_api_key_from_resolved_helper_with_ttl, resolve_api_key_helper_with_reader,
    };
    use crate::config::{PolicySources, SettingSource, SettingsPaths};
    use std::{
        collections::HashMap,
        fs,
        sync::{Arc, Mutex},
    };

    struct RecordingRunner(Mutex<Vec<String>>);

    impl ApiKeyHelperRunner for RecordingRunner {
        fn run(&self, command: &str, _timeout_ms: u64) -> ApiKeyHelperRun {
            let mut calls = self.0.lock().expect("runner calls");
            calls.push(command.to_owned());
            let call_number = calls.len();
            ApiKeyHelperRun {
                failed: false,
                timed_out: false,
                exit_code: Some(0),
                stderr: String::new(),
                stdout: format!("key-{command}-{call_number}"),
                spawn_error: None,
            }
        }
    }

    struct DenyGate;

    impl ApiKeyHelperGate for DenyGate {
        fn may_execute(&self, _request: ApiKeyHelperRequest) -> bool {
            false
        }
    }

    #[test]
    fn command_and_provenance_use_one_settings_snapshot() {
        let root = tempfile::tempdir().expect("snapshot test root");
        let home = root.path().join("codeness");
        let legacy = root.path().join("legacy");
        let cwd = root.path().join("project");
        let managed = root.path().join("managed");
        fs::create_dir_all(cwd.join(".claude")).expect("project settings directory");
        let project_file = cwd.join(".claude/settings.json");
        fs::write(&project_file, "{}").expect("project settings placeholder");
        let paths = SettingsPaths::from_parts(&home, &legacy, &cwd, &managed);
        let reads = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let reads_for_reader = Arc::clone(&reads);
        let resolved_project_file = paths
            .project_settings_file(SettingSource::Project)
            .expect("resolved project settings path");
        let project_file_for_reader = resolved_project_file.clone();
        let helper = resolve_api_key_helper_with_reader(
            false,
            &paths,
            &[SettingSource::Project],
            &PolicySources::default(),
            move |file| {
                let key = file.to_string_lossy().into_owned();
                let mut counts = reads_for_reader.lock().expect("read counter");
                *counts.entry(key.clone()).or_default() += 1;
                // A second read of this file would return a different command.
                // The resolver must retain command and provenance from the
                // same first read instead of pairing P with a later U or None.
                if file == project_file_for_reader {
                    if counts[&key] == 1 {
                        Some(serde_json::json!({"apiKeyHelper": "P"}))
                    } else {
                        Some(serde_json::json!({"apiKeyHelper": "U"}))
                    }
                } else {
                    None
                }
            },
        )
        .expect("project helper is resolved");

        assert_eq!(helper.command, "P");
        assert_eq!(helper.provenance, ApiKeyHelperProvenance::ProjectOrLocal);
        let reads = reads.lock().expect("read counter");
        assert_eq!(
            reads[&resolved_project_file.to_string_lossy().into_owned()],
            1
        );
        assert!(
            reads.values().all(|count| *count == 1),
            "settings documents must each be read once: {reads:?}"
        );
    }

    #[test]
    fn cached_key_is_bound_to_command_provenance_and_settings_directory() {
        clear_api_key_helper_cache();
        let runner = RecordingRunner(Mutex::new(Vec::new()));
        let allow_gate = AllowAllHelperExecution;
        let cases = [
            ("P", ApiKeyHelperProvenance::Merged, "/project", "key-P-1"),
            (
                "P",
                ApiKeyHelperProvenance::ProjectOrLocal,
                "/project",
                "key-P-2",
            ),
            (
                "P",
                ApiKeyHelperProvenance::ProjectOrLocal,
                "/another-project",
                "key-P-3",
            ),
        ];
        for (command, provenance, cwd, expected) in cases {
            let helper = ResolvedApiKeyHelper {
                command: command.to_owned(),
                provenance,
                settings_cwd: std::path::PathBuf::from(cwd),
            };
            assert_eq!(
                get_api_key_from_resolved_helper_with_ttl(
                    &helper,
                    false,
                    &runner,
                    &allow_gate,
                    1_000,
                    300_000,
                )
                .expect("helper execution"),
                Some(expected.to_owned())
            );
        }

        let helper = ResolvedApiKeyHelper {
            command: "P".to_owned(),
            provenance: ApiKeyHelperProvenance::ProjectOrLocal,
            settings_cwd: std::path::PathBuf::from("/another-project"),
        };
        assert_eq!(
            get_api_key_from_resolved_helper_with_ttl(
                &helper, false, &runner, &DenyGate, 1_001, 300_000,
            )
            .expect("denied cached helper returns no key"),
            None
        );
        assert_eq!(
            *runner.0.lock().expect("runner calls"),
            ["P".to_owned(), "P".to_owned(), "P".to_owned()]
        );
        clear_api_key_helper_cache();
    }
}
