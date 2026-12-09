//! Local authentication for the Rust-native CodeNess CLI.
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
/// the difference between parity and a footgun: a FedStart operator whose
/// mistyped base quietly pointed a real login at `claude.com` would get a token
/// exchanged with Anthropic instead of their IdP, with nothing printed to say so.
///
/// The pin is NOT itself narrowed by the allowlist. `CLAUDE_CODE_OAUTH_TOKEN_URL`
/// has no legacy counterpart (measured: 0 hits in `src/`) and exists to make a
/// non-Anthropic IdP reachable; gating it would break a working configuration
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
fn resolve_authorize_url(custom_base: &Option<String>) -> Result<String> {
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
/// rewrite an approved FedStart deployment would authorize against its own IdP
/// and then send the user to Anthropic's callback page.
fn resolve_manual_redirect_url(custom_base: &Option<String>) -> String {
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

#[cfg(test)]
use std::cell::RefCell;

#[cfg(test)]
thread_local! {
    static TEST_CONFIG_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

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
    /// from the environment or from a Rust-persisted `oauth.json`. A false here
    /// means "no usable OAuth credential right now", not "the OAuth flow is
    /// unsupported" — `auth login --manual` and `auth login --refresh-token`
    /// both work and flip this to true on success.
    pub oauth_supported: bool,
    pub persistent_credentials: bool,
    pub config_dir: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProviderInfo {
    format: String,
    api_key_env: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct StoredOAuth {
    // Legacy `OAuthTokens` (`src/services/oauth/types.ts:1-6`) is camelCase
    // (`accessToken`/`refreshToken`/`expiresAt` in **milliseconds**). The
    // aliases below let a restored legacy-shaped record in `~/.codeness`
    // be read; serialisation stays snake_case so new writes are unchanged.
    // This does not read `~/.doge` credentials — the file must already be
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
                    .map(redacted_presence)
                    .unwrap_or("<absent>"),
            )
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("subscription_type", &self.subscription_type)
            .field("rate_limit_tier", &self.rate_limit_tier)
            .field("account", &self.account)
            .finish()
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
            value
                .map(|text| serde_json::Value::String(text.clone()))
                .unwrap_or(serde_json::Value::Null)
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
        if let Some(organization) = &account.organization {
            if !organization.is_empty() {
                properties.push(AuthTextProperty {
                    label: Some("Organization"),
                    value: organization.clone(),
                });
            }
        }
        if let Some(email) = &account.email {
            if !email.is_empty() {
                properties.push(AuthTextProperty {
                    label: Some("Email"),
                    value: email.clone(),
                });
            }
        }
    }
    properties
}

/// `getProxyUrl()` (`src/utils/proxy.ts:64-66`): lowercase variants win over
/// uppercase, in this order.
fn proxy_url_from(mut lookup: impl FnMut(&str) -> Option<String>) -> Option<String> {
    ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"]
        .into_iter()
        .find_map(|name| lookup(name))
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
    fs::read(&path)
        .ok()
        .filter(|contents| !contents.is_empty())
        .map(|_| path)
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
/// legacy's `DOGE_API_KEY` fallback row.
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
    let has_api_key_env_var = js_env("DOGE_API_KEY").is_some() && !is_running_on_homespace();
    if !has_auth_property && has_api_key_env_var {
        lines.push("API key: DOGE_API_KEY".to_owned());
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
            "OAuth token refresh failed (HTTP {}): {}. Check your network connection and verify your refresh token.",
            status,
            message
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
/// one year, requested as the snake_case `expires_in` field of the token POST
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
    response.json().ok()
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
    let body: serde_json::Value = response
        .json()
        .context("OAuth roles endpoint returned invalid JSON")?;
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
    let body: serde_json::Value = response
        .json()
        .context("OAuth API-key endpoint returned invalid JSON")?;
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
            if stored.account.is_none() {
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
        }
        _ => {}
    }
    if stored.account.is_some() {
        if let Ok(api_base) = configured_api_base_url() {
            let _ = fetch_and_store_user_roles_with_base(&mut stored, &api_base);
        }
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
    if stored.account.is_none() {
        if let Some(account) = account_info_from_env() {
            stored.account = Some(account);
            changed = true;
        }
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
                if let Err(error) = persist_account_info(&config_dir, &updated) {
                    eprintln!("codeness: could not persist OAuth account info: {error:#}");
                    return false;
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
const MAX_STORED_OAUTH_BYTES: u64 = 256 * 1024;

/// New credential files wrap the JSON payload in a DPAPI envelope. The marker
/// and scheme are deliberately distinct from the legacy plaintext record so a
/// reader can migrate old files without guessing from the presence of token
/// fields.
const CREDENTIAL_ENVELOPE_FIELD: &str = "codenessCredential";
const CREDENTIAL_ENVELOPE_VERSION: u32 = 1;
const DPAPI_CURRENT_USER_PROTECTION: &str = "dpapi-current-user";
const DPAPI_CREDENTIAL_ENTROPY: &[u8] = b"codeness.credential.v1";
/// Pre-rename envelope written by daily-driver builds before the codeness
/// rename (`claudexCredential`, legacy DPAPI entropy). Readers accept it so
/// existing credential files keep working across the rename; writers always
/// emit the current envelope, migrating files on the next write.
const LEGACY_CREDENTIAL_ENVELOPE_FIELD: &str = "claudexCredential";
const LEGACY_DPAPI_CREDENTIAL_ENTROPY: &[u8] = b"claudex.credential.v1";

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
                    .map(redacted_presence)
                    .unwrap_or("<absent>"),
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
    let authorize_url = resolve_authorize_url(&custom_base)?;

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
        (None, None) => resolve_manual_redirect_url(&custom_base),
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
    write_private_credential_file(path, contents)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialDocument<'a> {
    codeness_credential: CredentialEnvelope<'a>,
}

#[derive(Serialize)]
struct CredentialEnvelope<'a> {
    version: u32,
    protection: &'a str,
    payload: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCredentialEnvelope {
    version: u32,
    protection: String,
    payload: String,
}

#[cfg(windows)]
pub mod dpapi {
    use super::{DPAPI_CREDENTIAL_ENTROPY, LEGACY_DPAPI_CREDENTIAL_ENTROPY};
    use anyhow::{Context, Result, bail};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    fn blob(bytes: &[u8]) -> Result<DataBlob> {
        let length = u32::try_from(bytes.len())
            .context("credential payload exceeded the Windows DPAPI size limit")?;
        Ok(DataBlob {
            cb_data: length,
            pb_data: if bytes.is_empty() {
                null_mut()
            } else {
                bytes.as_ptr().cast_mut()
            },
        })
    }

    fn copy_output(output: DataBlob) -> Vec<u8> {
        let bytes = if output.pb_data.is_null() || output.cb_data == 0 {
            Vec::new()
        } else {
            // SAFETY: successful DPAPI calls return a LocalAlloc buffer of
            // exactly `cb_data` bytes.
            unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) }.to_vec()
        };
        if !output.pb_data.is_null() {
            // SAFETY: DPAPI allocated this buffer with LocalAlloc.
            unsafe {
                std::ptr::write_bytes(output.pb_data, 0, output.cb_data as usize);
                LocalFree(output.pb_data.cast());
            }
        }
        bytes
    }

    pub fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
        protect_with(plaintext, DPAPI_CREDENTIAL_ENTROPY)
    }

    pub(super) fn protect_with(plaintext: &[u8], entropy_bytes: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plaintext)?;
        let entropy = blob(entropy_bytes)?;
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: all pointers reference live inputs/outputs for the duration of
        // the call, and no UI prompt is permitted.
        let protected = unsafe {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if protected == 0 {
            bail!(
                "Windows DPAPI encryption failed: {}. Run 'codeness auth login' again to re-create the credential file.",
                std::io::Error::last_os_error()
            );
        }
        Ok(copy_output(output))
    }

    pub fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
        unprotect_with(ciphertext, DPAPI_CREDENTIAL_ENTROPY)
    }

    /// Decrypt an envelope written before the codeness rename (legacy DPAPI
    /// entropy). Fallback only — `protect` always uses the current entropy,
    /// so rewritten files migrate automatically.
    pub fn unprotect_legacy(ciphertext: &[u8]) -> Result<Vec<u8>> {
        unprotect_with(ciphertext, LEGACY_DPAPI_CREDENTIAL_ENTROPY)
    }

    fn unprotect_with(ciphertext: &[u8], entropy_bytes: &[u8]) -> Result<Vec<u8>> {
        let input = blob(ciphertext)?;
        let entropy = blob(entropy_bytes)?;
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: all pointers reference live inputs/outputs for the duration of
        // the call, and no UI prompt is permitted.
        let plaintext = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if plaintext == 0 {
            bail!(
                "Windows DPAPI decryption failed: {}. The credential file may belong to a different Windows user or machine; run 'codeness auth login' again to re-authenticate.",
                std::io::Error::last_os_error()
            );
        }
        Ok(copy_output(output))
    }
}

#[cfg(windows)]
fn protect_credential_payload(plaintext: &[u8]) -> Result<Vec<u8>> {
    dpapi::protect(plaintext)
}

#[cfg(windows)]
fn unprotect_credential_payload(ciphertext: &[u8]) -> Result<Vec<u8>> {
    dpapi::unprotect(ciphertext)
}

#[cfg(not(windows))]
fn protect_credential_payload(_plaintext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

#[cfg(not(windows))]
fn unprotect_credential_payload(_ciphertext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

#[cfg(windows)]
fn unprotect_legacy_credential_payload(ciphertext: &[u8]) -> Result<Vec<u8>> {
    dpapi::unprotect_legacy(ciphertext)
}

#[cfg(not(windows))]
fn unprotect_legacy_credential_payload(_ciphertext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn encode_credential_document(contents: &[u8]) -> Result<Vec<u8>> {
    let encrypted = protect_credential_payload(contents)
        .context("could not protect credential payload with Windows DPAPI")?;
    let payload = URL_SAFE_NO_PAD.encode(encrypted);
    let document = CredentialDocument {
        codeness_credential: CredentialEnvelope {
            version: CREDENTIAL_ENVELOPE_VERSION,
            protection: DPAPI_CURRENT_USER_PROTECTION,
            payload: &payload,
        },
    };
    serde_json::to_vec(&document).context("could not serialize the protected credential envelope")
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
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not read {what} {}; {recovery}", path.display()))?;
    if metadata.len() > max_bytes {
        bail!(
            "{what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    let bytes = fs::read(path)
        .with_context(|| format!("could not read {what} {}; {recovery}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "{what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    let document = strip_utf8_bom(&bytes);
    let value: serde_json::Value = serde_json::from_slice(document)
        .with_context(|| format!("invalid {what} {}; {recovery}", path.display()))?;
    // Accept the pre-rename envelope field too, so credential files written
    // by daily-driver builds before the codeness rename keep decrypting
    // after an upgrade instead of stranding the user signed out.
    let envelope_value = value
        .get(CREDENTIAL_ENVELOPE_FIELD)
        .or_else(|| value.get(LEGACY_CREDENTIAL_ENVELOPE_FIELD));
    let Some(envelope_value) = envelope_value else {
        return Ok(document.to_vec());
    };
    let envelope: StoredCredentialEnvelope = serde_json::from_value(envelope_value.clone())
        .with_context(|| {
            format!(
                "invalid protected credential envelope in {what} {}; {recovery}",
                path.display()
            )
        })?;
    if envelope.version != CREDENTIAL_ENVELOPE_VERSION {
        bail!(
            "{what} {} uses unsupported protected-credential version {}; {recovery}",
            path.display(),
            envelope.version
        );
    }
    if envelope.protection != DPAPI_CURRENT_USER_PROTECTION {
        bail!(
            "{what} {} uses an unsupported credential protection scheme; {recovery}",
            path.display()
        );
    }
    let encrypted = URL_SAFE_NO_PAD
        .decode(envelope.payload.as_bytes())
        .with_context(|| {
            format!(
                "protected {what} {} has an invalid payload encoding; {recovery}",
                path.display()
            )
        })?;
    // Legacy envelopes were protected with the pre-rename DPAPI entropy;
    // try the current entropy first, then the legacy one, so either era's
    // file decrypts for the current user.
    let plaintext = unprotect_credential_payload(&encrypted)
        .or_else(|_| unprotect_legacy_credential_payload(&encrypted))
        .with_context(|| {
            format!(
                "could not decrypt protected {what} {} for the current Windows user; {recovery}",
                path.display()
            )
        })?;
    if plaintext.len() as u64 > max_bytes {
        bail!(
            "decrypted {what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    Ok(plaintext)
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
    if let Some(warning) =
        write_oauth_credentials(&path, crate::json::to_string_js(stored)?.as_bytes())?
    {
        eprintln!("{warning}");
    }
    Ok(())
}

fn persist_oauth(stored: &StoredOAuth) -> Result<()> {
    let config_dir = config_dir()?;
    persist_account_info(&config_dir, stored)?;
    // Any successful login/authenticate path writes through here, so it is the
    // one place that must lift the logout tombstone.
    clear_upstream_oauth_logged_out(&config_dir)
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
    let oauth_path = config_dir.join("oauth.json");
    let removed = oauth_path.is_file();
    if removed {
        fs::remove_file(&oauth_path)?;
    }
    mark_upstream_oauth_logged_out(&config_dir)?;
    if let Ok(paths) = crate::config::SettingsPaths::resolve() {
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

/// Inspect only names and presence bits; never return credential contents.
pub fn inspect() -> Result<AuthStatus> {
    let config_dir = config_dir()?;
    let provider = read_provider(&config_dir)?;
    // A Claude Code sign-in at the standard location is a usable credential
    // too; report it so `auth status` and the first-run banner agree with the
    // request path.
    let stored_record = usable_oauth_record(&config_dir);
    let stored = stored_record.as_ref().map(|(record, _)| record);
    let persistent_credentials = stored.is_some();

    let mut candidates = vec!["CODENESS_API_KEY"];
    if let Some(name) = provider.api_key_env.as_deref() {
        if is_safe_env_name(name) {
            candidates.push(name);
        }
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
    let contents = read_private_credential_file(
        &path,
        MAX_STORED_OAUTH_BYTES,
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
    !value.access_token.trim().is_empty() && !oauth_expired_with_buffer(value.expires_at)
}

/// Claude Code's own config home, read-only.
///
/// `$CLAUDE_CONFIG_DIR` is Claude Code's documented relocation knob and wins
/// outright. With it unset, the default `~/.claude` is consulted only when this
/// process is not pinned to an isolated CodeNess home: `$CODENESS_CONFIG_DIR`
/// means "do not borrow another user's default home", the same rule
/// `SettingsResolver::doge_root` applies to `~/.doge`.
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
    #[cfg(test)]
    if TEST_CONFIG_DIR.with(|value| value.borrow().is_some()) {
        // Tests pin the credential home through `TEST_CONFIG_DIR`; never let a
        // developer's real `~/.claude` decide a fixture's outcome.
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
    stored_oauth_is_usable(record) && should_use_claude_ai_auth(&record.scopes)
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
        let Ok(contents) = read_private_credential_file(
            &path,
            MAX_STORED_OAUTH_BYTES,
            "Claude Code credentials",
            "sign in with Claude Code again",
        ) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&contents) else {
            continue;
        };
        let value = if provenance == OAuthProvenance::ClaudeCodeCredentialsJson {
            value.get("claudeAiOauth").cloned().unwrap_or(value)
        } else {
            value
        };
        if let Ok(record) = serde_json::from_value::<StoredOAuth>(value) {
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
/// authenticated Claude Code is not asked to sign in again.
fn usable_oauth_record(config_dir: &Path) -> Option<(StoredOAuth, &'static str)> {
    if let Ok(record) = read_stored_oauth(config_dir) {
        if stored_oauth_is_usable(&record) {
            return Some((record, "Rust oauth.json"));
        }
    }
    let located = upstream_oauth_record(config_dir, usable_for_inference)?;
    Some((located.record, located.provenance.label()))
}

/// An access token inherited from Claude Code's config home, if any.
///
/// `SettingsResolver` uses this after its own `oauth.json` read so the request
/// credential matches what [`turn_has_credential`] already accepted.
pub(crate) fn upstream_oauth_token(config_dir: &Path) -> Option<String> {
    upstream_oauth_record(config_dir, usable_for_inference)
        .map(|located| located.record.access_token)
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
    usable_oauth_record(config_dir).map(|(record, _)| record.access_token)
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
    usable_oauth_record(config_dir).map(|(record, _)| (record.access_token, record.scopes))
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
    #[cfg(test)]
    if let Some(path) = TEST_CONFIG_DIR.with(|value| value.borrow().clone()) {
        return Ok(path);
    }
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
        .map(normalize_format)
        .unwrap_or_else(|| "anthropic".to_owned());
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
    if url.query().is_some()
        || url.fragment().is_some()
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
/// token counts as expired **5 minutes before** its stated expiry, so a request
/// in flight never races the boundary. Deliberately separate from
/// [`oauth_expired`], which answers "is this credential usable at all" for
/// `auth status` and has no such buffer in legacy.
fn oauth_expired_with_buffer(expires_at: Option<u64>) -> bool {
    let Some(expires_at) = expires_at else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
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
            .and_then(|record| record.account)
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
    // in this CLI's `oauth.json` or in an existing Claude Code sign-in.
    if stored_claude_ai_token(
        usable_oauth_record(config_dir)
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
/// `getAnthropicApiKeyWithSource` composition, with one deliberate CodeNess
/// extension: the two credential names this port documents for its own users
/// — `CODENESS_API_KEY` and `ANTHROPIC_API_KEY` — count as authentication.
/// The legacy audit refused them because the fork it was compared against read
/// only `DOGE_API_KEY`; for a standalone CodeNess install, a user who exported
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
///    `DOGE_API_KEY`/stored key, print mode's `preferThirdPartyAuthentication`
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
        .map(|resolved| resolved.source != "none")
        .unwrap_or(false)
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
    let external_api_key = js_truthy_env("DOGE_API_KEY").is_some() && !managed;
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
    // Process-wide table of per-config-dir refresh mutexes. `Weak` entries let a
    // directory fall out once no refresh is in flight, so a long-lived process
    // does not pin one mutex per config dir it has ever seen.
    static REFRESH_FLIGHTS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, std::sync::Weak<Mutex<()>>>>,
    > = std::sync::OnceLock::new();

    let flight_lock = |config_dir: &Path| -> std::sync::Arc<Mutex<()>> {
        let registry = REFRESH_FLIGHTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        let mut flights = registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = flights.get(config_dir).and_then(|weak| weak.upgrade()) {
            return existing;
        }
        let flight = std::sync::Arc::new(Mutex::new(()));
        flights.insert(config_dir.to_path_buf(), std::sync::Arc::downgrade(&flight));
        flight
    };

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
    let flight = flight_lock(config_dir);
    let _flight_guard = flight
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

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
                let _enrich_lock = acquire_refresh_file_lock(config_dir, lock_wait);
                let current_candidates = oauth_candidates(config_dir);
                if let Some(current) =
                    candidate_with_provenance(&current_candidates, OAuthProvenance::NativeOauthJson)
                    && current.record.access_token != fresh.access_token
                    && let Some(credential) =
                        adoptable_credential(&current.record, failed_access_token)
                {
                    return Ok(Some(credential));
                }
                if let Err(error) = persist_account_info(config_dir, &fresh) {
                    eprintln!(
                        "codeness: could not persist the enriched OAuth credential: {error:#}; \
                         continuing with the in-memory token"
                    );
                }
            }
            Ok(Some(RefreshedCredential {
                access_token: fresh.access_token,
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

/// Legacy `saveApiKey`'s config-store arm (`src/utils/auth.ts:1098-1164`):
/// validate the key, write `primaryApiKey` into the global config, and append
/// its `normalizeApiKeyForConfig` suffix to
/// `customApiKeyResponses.approved`. Legacy also tries the macOS keychain
/// first; that arm is not ported, and its own failure path is exactly this
/// config write. Any error here fails the caller's login.
fn store_primary_api_key(api_key: &str, paths: &crate::config::SettingsPaths) -> Result<()> {
    if !is_valid_api_key(api_key) {
        bail!(
            "Invalid API key format. API key must contain only alphanumeric characters, dashes, and underscores."
        );
    }
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.codeness_home.join("backups");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let loaded = crate::config::load_global_config(&file, &defaults, &backup_dir, now_ms);
    for message in &loaded.messages {
        eprintln!("{message}");
    }
    let mut config = loaded.config;
    let object = config
        .as_object_mut()
        .context("global config is not a JSON object")?;
    object.insert(
        "primaryApiKey".to_owned(),
        serde_json::Value::String(api_key.to_owned()),
    );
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
    if !approved
        .iter()
        .any(|value| value.as_str() == Some(normalized.as_str()))
    {
        approved.push(serde_json::Value::String(normalized));
    }
    responses
        .entry("rejected")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    crate::config::save_global_config_with_backup_dir(&file, &config, &defaults, Some(&backup_dir))
        .with_context(|| format!("could not persist the API key to {}", file.display()))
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

/// Legacy `getGlobalClaudeFile` (`src/utils/env.ts:18-34`) lives in exactly one
/// place — [`crate::config::SettingsPaths::legacy_global_config_file`]. This
/// module used to carry its own faithful copy while `config.rs` carried a
/// simplified `.claude.json`-only one, and six production call sites read the
/// simplified one: a split-brain where the same user's approval lived in
/// `.config.json` (or `.claude-local-oauth.json`) and the reader looked at
/// `.claude.json`. The ladder was collapsed into the settings-path type so the
/// suffix helper here and the resolver there cannot drift apart. `oauth_config_file_suffix`
/// above is the piece `config.rs` calls back into.

fn read_json_file(path: &Path) -> Option<serde_json::Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
}

/// Legacy `readCustomApiStorage().apiKey` (`src/utils/customApiStorage.ts:38-81`)
/// on this host: `getSecureStorage()` is the plaintext store off macOS
/// (`src/utils/secureStorage/index.ts:10-16`), so the key lives in
/// `{legacy_home}/.credentials.json` under `customApiEndpoint` — either the
/// providers-shaped object (current id match, else the first valid entry) or the
/// old single-endpoint shape. An empty-string stored key is JS-falsy in
/// `apiKeyEnv || persistedCustomApiKey` (`auth.ts:258`), so it maps to `None`.
/// The macOS keychain wrapper (`createFallbackStorage(macOsKeychainStorage, …)`)
/// has no Rust equivalent and does not apply on this host.
fn custom_api_key_from_store(legacy_home: &Path) -> Option<String> {
    let data = read_json_file(&legacy_home.join(".credentials.json"))?;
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

/// ---------------------------------------------------------------------------
/// `apiKeyHelper` execution + TTL cache
/// (`src/utils/auth.ts:82`, `:354-381`, `:434-607`)
/// ---------------------------------------------------------------------------
///
/// Legacy does not merely *report* an `apiKeyHelper`: it runs the configured
/// shell command, trims stdout, and uses that as the API key
/// (`auth.ts:562-577`), cached for `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`
/// (default 5 min, `auth.ts:82`, `:439-454`). Until this section the Rust port
/// had no such thing — `auth.rs` said so outright ("a cache this tree never
/// populates (no helper subprocess execution exists in Rust)"), and
/// `api.rs:1767` repeated it. This is the executor half only.
///
/// ## Trust is NOT decided here — by design
///
/// Legacy refuses to run a project-/local-settings helper before the workspace
/// trust dialog (`auth.ts:550-560`, mirrored by `prefetchApiKeyFromApiKeyHelperIfSafe`
/// at `:595-607`). That enforcement belongs to another lane, so it is a
/// parameter here: [`ApiKeyHelperGate::may_execute`] is consulted immediately
/// before the spawn and, if it says no, nothing is executed and `None` is
/// returned exactly like legacy's `return null`. The default
/// [`AllowAllHelperExecution`] adds no policy of its own — it exists so this
/// module can be used before a gate is wired, not to stand in for one. A gate
/// implementation needs only the *provenance* the port already computes
/// ([`configured_api_key_helper_provenance`]), never the cache internals.
///
/// ## It must not become a Doge credential source
///
/// The ratified contract is that explicit provider routes never borrow a
/// stored Doge credential (`config.rs:830 doge_api_key`). Reading that rule
/// the other way — a helper output flowing into provider resolution — would
/// silently reverse it, so this executor is reachable ONLY from
/// [`anthropic_api_key_with_source`] (legacy's Anthropic provenance path,
/// `auth.ts:324-341`) and from callers a gate wraps. Nothing in
/// `SettingsResolver` reads this cache; `config.rs` has a test pinning that.
///
/// ## Recorded divergences (never invented around)
///
/// - SWR refresh is *blocking* here. Legacy returns the stale value at once and
///   refreshes in the background (`auth.ts:484-494`); a synchronous port cannot
///   own a promise, so a stale read runs the helper inline and still returns
///   the stale value — the observable value is identical, the latency is not.
///   Concurrent cold reads are deduplicated by holding the run lock and
///   re-checking the cache, which is legacy's `_apiKeyHelperInflight` outcome
///   (`:497`) for the value, if not for the concurrency.
/// - `_apiKeyHelperEpoch` is kept (`:457-466`, `:512`, `:518`, `:536`) so a
///   [`clear_api_key_helper_cache`] from another thread between the decision to
///   run and the write-back still prevents a stale write.
/// - `execa`'s `exitCode: undefined` on a spawn failure prints `exited undefined`
///   in legacy; this port says `could not be started: <os error>` instead.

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
    use crate::config::{SettingSource, settings_for_source};
    if bare {
        return settings_for_source(paths, SettingSource::Flag, policy)
            .as_ref()
            .and_then(|settings| settings.get("apiKeyHelper"))
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }
    let effective = crate::config::load_settings_with_errors(paths, enabled, policy, None)
        .settings
        .get("apiKeyHelper")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)?;
    // A helper whose ONLY declaration is the legacy fork's home file is not
    // configured, as far as this CLI is concerned.
    //
    // `files_for_source(User)` merges `~/.doge/settings.json` first
    // (`rust/config.rs:2339-2351`), so a legacy-era `apiKeyHelper` reaches the
    // effective value whenever no native file overrides it. Executing it would
    // be exactly what CLAUDE.md promises not to happen — "the Rust CLI uses
    // ~/.codeness and never reads old credentials automatically" — and a helper
    // is the one setting key that RUNS a command rather than supplying a value,
    // so the automatic read here is automatic execution. Parity says run it
    // (legacy's chain includes that file, and B12's merge made the port run it);
    // the fork's contract says no. The guard wins, following the ratified
    // lane-12 precedent in `docs/rust-rewrite/PROGRESS.md` ("Parity vs the
    // fork's credential contract could not both hold; guard wins").
    //
    // What stays reachable: any native declaration — `~/.codeness/config.json`,
    // `~/.codeness/settings.json`, `--settings` (bare or not), or managed policy
    // — plus the value repeated in a project/local file, which remains
    // ProjectOrLocal-provenanced and trust-gated as before. The comparison is
    // string equality on the effective value, the same deliberately loose rule
    // `api_key_helper_from_project_or_local_settings` uses, so a native file
    // carrying the identical command counts as a native declaration.
    if !native_declares_helper(paths, enabled, policy, &effective) {
        return None;
    }
    Some(effective)
}

/// Whether any settings file the Rust CLI itself owns declares `effective` as
/// its `apiKeyHelper` — everything except the legacy home's user file. See
/// [`configured_api_key_helper`] for why the distinction is enforced there.
///
/// "Native" here is broad on purpose: Project and Local count, because a
/// repository declaring a helper is legitimate — what makes those two unsafe is
/// running them UNTRUSTED, and `helper_execution_decision` already gates exactly
/// that via `ApiKeyHelperProvenance::ProjectOrLocal`. This function only answers
/// "does a non-legacy file declare it", so it must not double as the trust check.
fn native_declares_helper(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
    effective: &str,
) -> bool {
    // The legacy user file is the only suppressed source, so iterate every
    // file each enabled source reads and drop just that one. Reading the files
    // directly rather than the merged value is what makes the question
    // answerable at all — the merged value cannot say which file it came from.
    let declared_in = |file: &std::path::Path| -> bool {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("apiKeyHelper")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|value| value == effective)
    };
    let legacy_home_file = paths.legacy_user_settings_file();
    let mut sources: Vec<crate::config::SettingSource> = enabled.to_vec();
    // Flag and Policy are not always in `enabled` (bare mode reads Flag alone;
    // the enabled list is the settings-source selection), but a declaration in
    // either is always a native one, so consult them regardless.
    for extra in [
        crate::config::SettingSource::Flag,
        crate::config::SettingSource::Policy,
    ] {
        if !sources.contains(&extra) {
            sources.push(extra);
        }
    }
    for source in sources {
        for file in paths.files_for_source(source) {
            if file == legacy_home_file {
                continue;
            }
            if declared_in(&file) {
                return true;
            }
        }
    }
    // A `--settings` FLAG value that is not a readable file path (an inline
    // JSON object) is still operator-supplied and counts; `settings_for_source`
    // resolves both shapes.
    [
        crate::config::SettingSource::Flag,
        crate::config::SettingSource::Policy,
    ]
    .iter()
    .any(|source| {
        crate::config::settings_for_source(paths, *source, policy)
            .as_ref()
            .and_then(|settings| settings.get("apiKeyHelper"))
            .and_then(serde_json::Value::as_str)
            == Some(effective)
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
    use crate::config::{SettingSource, settings_for_source};
    let Some(effective) = configured_api_key_helper(false, paths, enabled, policy) else {
        return false;
    };
    [SettingSource::Project, SettingSource::Local]
        .iter()
        .filter_map(|source| settings_for_source(paths, *source, policy))
        .any(|settings| {
            settings
                .get("apiKeyHelper")
                .and_then(serde_json::Value::as_str)
                == Some(effective.as_str())
        })
}

/// The provenance a gate needs, as one call.
pub fn configured_api_key_helper_provenance(
    bare: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> ApiKeyHelperProvenance {
    use crate::config::{SettingSource, settings_for_source};
    if bare {
        return if configured_api_key_helper(true, paths, enabled, policy).is_some() {
            ApiKeyHelperProvenance::Flag
        } else {
            ApiKeyHelperProvenance::None
        };
    }
    if configured_api_key_helper(false, paths, enabled, policy).is_none() {
        return ApiKeyHelperProvenance::None;
    }
    if api_key_helper_from_project_or_local_settings(paths, enabled, policy) {
        return ApiKeyHelperProvenance::ProjectOrLocal;
    }
    // A flag-source helper that wins the merge is still flag-sourced; report it
    // so a gate can tell "the operator passed --settings" from "a repo did".
    if settings_for_source(paths, SettingSource::Flag, policy)
        .as_ref()
        .and_then(|settings| settings.get("apiKeyHelper"))
        .and_then(serde_json::Value::as_str)
        == configured_api_key_helper(false, paths, enabled, policy).as_deref()
    {
        return ApiKeyHelperProvenance::Flag;
    }
    ApiKeyHelperProvenance::Merged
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
        .take_while(|c| c.is_ascii_digit())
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
        let child = std::process::Command::new("cmd")
            .args(["/C", command])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();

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
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stdout
            .take();
        let stderr_pipe = child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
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
                    let treed = pid
                        .map(|pid| {
                            std::process::Command::new("taskkill")
                                .args(["/F", "/T", "/PID", &pid.to_string()])
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .status()
                                .map(|status| status.success())
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    if pid.is_some() && !treed {
                        let mut child = watchdog_child
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let _ = child.kill();
                    }
                    return;
                }
                {
                    let mut child = watchdog_child
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
        let stderr_reader = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut pipe) = stderr_pipe {
                let _ = pipe.read_to_string(&mut text);
            }
            text
        });
        let mut stdout = String::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut stdout);
        }
        let stderr = stderr_reader.join().unwrap_or_else(|_| String::new());

        // Pipes are closed, so the child should be gone or going. `kill` can
        // still fail, so this reap is bounded rather than trusted.
        let reaping_started = std::time::Instant::now();
        let status = loop {
            let polled = child
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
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

        let exit_code = status.as_ref().ok().and_then(|s| s.code());
        ApiKeyHelperRun {
            failed: killed.load(Ordering::SeqCst)
                || status.as_ref().map(|s| !s.success()).unwrap_or(true),
            timed_out: killed.load(Ordering::SeqCst),
            exit_code,
            stderr,
            stdout,
            spawn_error: status.as_ref().err().map(|e| e.to_string()),
        }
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

#[derive(Clone, Debug)]
struct ApiKeyHelperCache {
    value: String,
    timestamp_ms: u64,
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
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    if let Some(reason) = &result.spawn_error {
        if result.failed {
            bail!("apiKeyHelper could not be started: {reason}");
        }
    }
    if result.failed {
        let why = if result.timed_out {
            "timed out".to_owned()
        } else {
            format!("exited {}", result.exit_code.map(i64::from).unwrap_or(-1))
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
    let Some(command) = configured_api_key_helper(bare, paths, enabled, policy) else {
        return Ok(None);
    };
    let ttl = calculate_api_key_helper_ttl();
    let request = ApiKeyHelperRequest {
        provenance: configured_api_key_helper_provenance(bare, paths, enabled, policy),
        is_non_interactive,
    };

    // Fast path: a fresh cache never consults the gate and never spawns.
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
            Some(cached) if now_ms.saturating_sub(cached.timestamp_ms) < ttl => {
                return Ok(Some(cached.value.clone()));
            }
            // Stale: legacy hands back the stale value now and refreshes behind
            // it (`auth.ts:482-494`).
            Some(cached) => Some(cached.value.clone()),
            None => None,
        }
    };
    execute_and_cache(
        &command,
        request,
        stale.is_none(),
        stale.as_deref(),
        runner,
        gate,
        now_ms,
    )
    .map(Some)
}

/// The spawn + write-back half of `_runAndCache`, under the run lock so a
/// concurrent cold read waits and then finds the value the first run cached,
/// rather than executing the helper twice (legacy's `_apiKeyHelperInflight`
/// dedup, `auth.ts:496-502`).
fn execute_and_cache(
    command: &str,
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
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    // Whoever waited behind that lock may be re-running a read the thread that
    // won it has since resolved; legacy's dedup returns the same promise. The
    // cache is authoritative only if it is still fresh and no settings change
    // (epoch bump) happened while we waited.
    if epoch == helper_epoch() {
        let cache = helper_cache();
        if let Some(cached) = cache.as_ref() {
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
                    timestamp_ms: now_ms,
                });
                return Ok(value);
            }
            drop(cache);
            // Cold cache or a prior error: cache `' '` so callers cannot fall
            // back to OAuth (`auth.ts:532-534`).
            *helper_cache() = Some(ApiKeyHelperCache {
                value: " ".to_owned(),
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
    use api_key_helper_gate::{helper_execution_decision, persisted_trust_state};
    if configured_api_key_helper(bare, paths, enabled, policy).is_none() {
        return ApiKeyHelperCredential::NotConfigured;
    }
    let trust = persisted_trust_state(paths);
    let decision =
        helper_execution_decision(bare, is_non_interactive, paths, enabled, policy, &trust);
    // The intersection of legacy's two rules — see [`api_key_helper_gate`].
    if !decision.may_run {
        return ApiKeyHelperCredential::Gated;
    }
    let gate = api_key_helper_gate::ExecutorGate { trust };
    match get_api_key_from_api_key_helper(
        bare,
        is_non_interactive,
        paths,
        enabled,
        policy,
        &RealApiKeyHelperRunner,
        &gate,
        helper_now_ms(),
    ) {
        // `Ok(None)` is legacy's `return null` from the executor's own trust
        // check (`auth.ts:551-559`); the chain read above already covered that
        // case, so this is the "helper vanished between the two reads" shape and
        // behaves as not configured.
        Ok(None) => ApiKeyHelperCredential::NotConfigured,
        Ok(Some(value)) => ApiKeyHelperCredential::Key(value),
        Err(error) => ApiKeyHelperCredential::Failed(format!("apiKeyHelper failed: {error}")),
    }
}

/// `Date.now()` for the helper cache's TTL arithmetic.
fn helper_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

/// legacy force-casts into the system/init message (`src/utils/messages/
/// systemInit.ts:72`): `DOGE_API_KEY | apiKeyHelper | /login managed key |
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
/// 1. **bare** (`:236-249`, checked FIRST): `DOGE_API_KEY` env → configured
///    `apiKeyHelper` (flag-settings source only) → `none`. Never touches the
///    credential stores.
/// 2. `preferThirdPartyAuthentication` (`:262-267`; `bootstrap/state.ts:1234-
///    1237` = non-interactive && not `claude-vscode`, passed in by the caller):
///    env/custom-store key wins outright. The env half reads the legacy
///    `DOGE_API_KEY` first and then the native `CODENESS_API_KEY`; a CodeNess
///    process authenticates its transport from the latter, so its provenance
///    probe must not report "none" (or throw in CI) for the same key.
/// 3. CI-or-test (`:269-301`): with no `DOGE_API_KEY` and no OAuth env token
///    legacy **throws** `DOGE_API_KEY or CLAUDE_CODE_OAUTH_TOKEN env var is
///    required`; this port returns that `Err` verbatim. An env key resolves to
///    `DOGE_API_KEY`; an OAuth-token-only session resolves to `none` (this
///    function returns API keys only).
/// 4. env/custom-store key that the user approved (`:303-313`, checked via the
///    `customApiKeyResponses.approved` list in the legacy global config —
///    `config::get_custom_api_key_status`, config.rs:4110) → `DOGE_API_KEY`.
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
///   the `DOGE_API_KEY` env read (`auth.ts:253-255`).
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
        if let Some(key) = js_truthy_env("DOGE_API_KEY") {
            return Ok(AnthropicApiKey {
                key: Some(key),
                source: "DOGE_API_KEY",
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
        js_truthy_env("DOGE_API_KEY")
    };
    let native_api_key_env = if homespace {
        None
    } else {
        js_truthy_env("CODENESS_API_KEY")
    };
    // auth.ts:257-258: `apiKeyEnv || readCustomApiStorage().apiKey`. The native
    // name sits between the two: legacy remains first, but an explicitly set
    // CodeNess key outranks a stored custom-endpoint key it did not choose.
    let effective = api_key_env
        .clone()
        .or(native_api_key_env.clone())
        .or_else(|| custom_api_key_from_store(&paths.legacy_home));

    if prefer_third_party && effective.is_some() {
        return Ok(AnthropicApiKey {
            key: effective,
            source: "DOGE_API_KEY",
        });
    }

    if crate::config::env_truthy("CI") || env::var("NODE_ENV").is_ok_and(|value| value == "test") {
        // The file-descriptor read (auth.ts:271) has no Rust equivalent — see
        // the divergence note above. Legacy's throw condition is gated on
        // `apiKeyEnv`, NOT the effective key (auth.ts:279-287): a persisted
        // custom key alone does not satisfy it.
        let oauth_present = js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN").is_some()
            || js_truthy_env("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR").is_some();
        if api_key_env.is_none() && native_api_key_env.is_none() && !oauth_present {
            bail!(
                "Authentication required: set CODENESS_API_KEY (or legacy DOGE_API_KEY) or CLAUDE_CODE_OAUTH_TOKEN environment variable, or run 'codeness auth login' to authenticate"
            );
        }
        if let Some(key) = effective {
            return Ok(AnthropicApiKey {
                key: Some(key),
                source: "DOGE_API_KEY",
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
                source: "DOGE_API_KEY",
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

    // 6. /login managed key (auth.ts:343-346 → auth.ts:1084-1089).
    if let Some(key) = global_config
        .get("primaryApiKey")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Ok(AnthropicApiKey {
            key: Some(key.to_owned()),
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
        if positional_options && operands.is_empty() && unknown.is_empty() && verb.is_none() {
            if AuthVerbSpec::find(token).is_some() || token == "help" {
                operands.push(token.clone());
                operands.extend(queue.drain(..).cloned());
                break;
            }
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
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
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
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    /// Every case in `.loop/r53-auth-salvage/legacy-auth-probe*.txt`, as the
    /// `auth` command sees it (argv after the `auth` token), with what legacy
    /// did. Probes 3–8 print their label with a second, spurious `auth` token;
    /// probe3's `auth auth` (= argv `''`) → `error: unknown command ''` and
    /// `auth auth --` → parent help on stderr are what settle that reading, and
    /// the empty-string case here is the guard: parse it as the real verb list
    /// and the 26-byte error disappears.
    ///
    /// `Help(None)`/`Help(Some(v))` and `Invoke(v)` are what `command()` turns
    /// into stdout+rc 0 and an action call respectively; `NoVerb` is the
    /// stderr+rc 1 parent help; `Err(msg)` is `eprintln!` + rc 1.
    ///
    /// Four cases invoke a real action, which legacy recorded at runtime as the
    /// 232-byte git-bash warning (`probe6`, `probe8`): `login --email -h`,
    /// `login --email --help`, `login --email=x`. Those are asserted here as
    /// `Invoke("login")` — the parser's half of the contract — because what the
    /// action PRINTS on this machine is not a parse result.
    #[test]
    fn auth_dispatch_table_matches_every_probe_case() {
        // argv, expected outcome.
        let table: Vec<(Vec<&str>, &str)> = vec![
            // ---- probe.txt ----
            (vec![], "NoVerb"),
            (vec!["--help"], "Help(None)"),
            (vec!["-h"], "Help(None)"),
            (vec!["help"], "Help(None)"),
            (vec!["badverb"], "Err(error: unknown command 'badverb')"),
            (
                vec!["log-out"],
                "Err(error: unknown command 'log-out'\n(Did you mean logout?))",
            ),
            (vec!["status", "--help"], "Help(Some(status))"),
            (vec!["login", "--help"], "Help(Some(login))"),
            (vec!["logout", "--help"], "Help(Some(logout))"),
            (vec!["help", "status"], "Help(Some(status))"),
            (vec!["help", "badverb"], "NoVerb"),
            (
                vec!["stat"],
                "Err(error: unknown command 'stat'\n(Did you mean status?))",
            ),
            (vec!["login", "--help", "--json"], "Help(Some(login))"),
            (vec!["status", "--json", "--help"], "Help(Some(status))"),
            (vec!["STATUS"], "Err(error: unknown command 'STATUS')"),
            (vec!["help", "login"], "Help(Some(login))"),
            (vec!["help", "logout"], "Help(Some(logout))"),
            // ---- probe2.txt ----
            (vec!["status", "-h"], "Help(Some(status))"),
            (vec!["login", "-h"], "Help(Some(login))"),
            (vec!["logout", "-h"], "Help(Some(logout))"),
            // precedence finding #1, the half that runs the help scan:
            (vec!["badverb", "--help"], "Help(None)"),
            (vec!["--help", "badverb"], "Help(None)"),
            (
                vec!["hepl"],
                "Err(error: unknown command 'hepl'\n(Did you mean help?))",
            ),
            (
                vec!["logi"],
                "Err(error: unknown command 'logi'\n(Did you mean login?))",
            ),
            (vec!["lst"], "Err(error: unknown command 'lst')"),
            (vec!["LOGOUT"], "Err(error: unknown command 'LOGOUT')"),
            // precedence finding #1, the half that runs `help [command]` first —
            // and note `help --help` is NoVerb, not Help(None).
            (vec!["help", "help"], "NoVerb"),
            (vec!["help", "--help"], "NoVerb"),
            (vec!["-h", "extra"], "Help(None)"),
            // ---- probe3.txt ----
            (vec![""], "Err(error: unknown command '')"),
            (vec!["--"], "NoVerb"),
            (
                vec!["--bogus", "badverb"],
                "Err(error: unknown option '--bogus')",
            ),
            (
                vec!["badverb", "--bogus"],
                "Err(error: unknown command 'badverb')",
            ),
            (vec!["help", "-h"], "NoVerb"),
            (vec!["help", ""], "Help(None)"),
            (vec!["help", "help", "extra"], "NoVerb"),
            (
                vec!["status", "--json", "--text", "--help"],
                "Help(Some(status))",
            ),
            (vec!["-x", "--help"], "Help(None)"),
            (
                vec!["login", "--email"],
                "Err(error: option '--email <email>' argument missing)",
            ),
            // ---- probe4.txt ----
            (vec!["--help", "status"], "Help(None)"),
            (
                vec!["--json", "status"],
                "Err(error: unknown option '--json')",
            ),
            (
                vec!["status", "--te"],
                "Err(error: unknown option '--te'\n(Did you mean --text?))",
            ),
            (
                vec!["status", "--jso"],
                "Err(error: unknown option '--jso'\n(Did you mean --json?))",
            ),
            (
                vec!["login", "--bogus", "--email", "x"],
                "Err(error: unknown option '--bogus')",
            ),
            (
                vec!["login", "--email", "x", "--bogus"],
                "Err(error: unknown option '--bogus')",
            ),
            (
                vec!["logout", "extra", "--bogus"],
                "Err(error: unknown option '--bogus')",
            ),
            (
                vec!["status", "--text", "extra"],
                "Err(error: too many arguments for 'status'. Expected 0 arguments but got 1.)",
            ),
            (
                vec!["logou"],
                "Err(error: unknown command 'logou'\n(Did you mean logout?))",
            ),
            (
                vec!["stat2"],
                "Err(error: unknown command 'stat2'\n(Did you mean status?))",
            ),
            (vec!["helpstat"], "Err(error: unknown command 'helpstat')"),
            // ---- probe5.txt ----
            (vec!["login", "--help", "--bogus"], "Help(Some(login))"),
            (vec!["login", "--bogus", "--help"], "Help(Some(login))"),
            (vec!["status", "--help", "--text"], "Help(Some(status))"),
            (vec!["help", "badverb", "--help"], "NoVerb"),
            (
                vec!["status", "--", "extra"],
                "Err(error: too many arguments for 'status'. Expected 0 arguments but got 1.)",
            ),
            (vec!["--help", "--", "status"], "Help(None)"),
            (vec!["help", "status", "extra"], "Help(Some(status))"),
            (vec!["log-out", "--help"], "Help(None)"),
            (
                vec!["log-out", "extra"],
                "Err(error: unknown command 'log-out'\n(Did you mean logout?))",
            ),
            // ---- probe6.txt ----
            // precedence finding #2 both ways: here `-h` is scanned before
            // `--email`, so the missing value wins…
            (
                vec!["login", "-h", "--email"],
                "Err(error: option '--email <email>' argument missing)",
            ),
            // …and here `--email` eats `-h` and the action runs.
            (vec!["login", "--email", "-h"], "Invoke(login)"),
            (vec!["login", "--email", "--help"], "Invoke(login)"),
            (
                vec!["status", "--json", "-h", "extra"],
                "Help(Some(status))",
            ),
            (vec!["status", "extra", "-h"], "Help(Some(status))"),
            (vec!["--login"], "Err(error: unknown option '--login')"),
            (vec!["login", "--manual"], "Invoke(login)"),
            (vec!["login", "--refresh-token", "X"], "Invoke(login)"),
            (
                // A value-taking hidden option with no value still reports the
                // missing argument through the SAME mechanism as --email: hidden
                // changes what is listed, not how it parses.
                vec!["login", "--refresh-token"],
                "Err(error: option '--refresh-token <TOKEN>' argument missing)",
            ),
            // ---- probe7.txt ----
            (vec!["xqz"], "Err(error: unknown command 'xqz')"),
            (vec!["zzz"], "Err(error: unknown command 'zzz')"),
            (
                vec!["log"],
                "Err(error: unknown command 'log'\n(Did you mean login?))",
            ),
            (vec!["st"], "Err(error: unknown command 'st')"),
            (
                vec!["hel"],
                "Err(error: unknown command 'hel'\n(Did you mean help?))",
            ),
            (
                vec!["helpp"],
                "Err(error: unknown command 'helpp'\n(Did you mean help?))",
            ),
            (
                vec!["out"],
                "Err(error: unknown command 'out'\n(Did you mean logout?))",
            ),
            (
                vec!["login-"],
                "Err(error: unknown command 'login-'\n(Did you mean login?))",
            ),
            (vec!["status", "--h"], "Err(error: unknown option '--h')"),
            (
                vec!["login", "--emai"],
                "Err(error: unknown option '--emai'\n(Did you mean --email?))",
            ),
            (
                vec!["login", "--consol"],
                "Err(error: unknown option '--consol'\n(Did you mean --console?))",
            ),
            // ---- probe8.txt ----
            (
                vec!["status", "--sso"],
                "Err(error: unknown option '--sso'\n(Did you mean --json?))",
            ),
            (
                vec!["status", "--console"],
                "Err(error: unknown option '--console')",
            ),
            (
                vec!["status", "--jsonn"],
                "Err(error: unknown option '--jsonn'\n(Did you mean --json?))",
            ),
            (
                vec!["login", "--json"],
                "Err(error: unknown option '--json'\n(Did you mean --sso?))",
            ),
            (vec!["login", "--email=x"], "Invoke(login)"),
            (
                vec!["login", "--console=x"],
                "Err(error: unknown option '--console=x'\n(Did you mean --console?))",
            ),
            (
                vec!["logout", "--json"],
                "Err(error: unknown option '--json')",
            ),
            (
                vec!["logout", "--jso"],
                "Err(error: unknown option '--jso')",
            ),
            (vec!["--te"], "Err(error: unknown option '--te')"),
            (vec!["--status"], "Err(error: unknown option '--status')"),
            (
                vec!["--hepl"],
                "Err(error: unknown option '--hepl'\n(Did you mean --help?))",
            ),
            (
                vec!["--hlep"],
                "Err(error: unknown option '--hlep'\n(Did you mean --help?))",
            ),
            (
                vec!["--helpp"],
                "Err(error: unknown option '--helpp'\n(Did you mean --help?))",
            ),
            (
                vec!["status", "--text=x"],
                "Err(error: unknown option '--text=x'\n(Did you mean --text?))",
            ),
            // ---- actions that must still be reached ----
            (vec!["status"], "Invoke(status)"),
            (vec!["status", "--json"], "Invoke(status)"),
            (vec!["status", "--text"], "Invoke(status)"),
            (vec!["logout"], "Invoke(logout)"),
            (vec!["login"], "Invoke(login)"),
            (vec!["login", "--sso"], "Invoke(login)"),
            (vec!["login", "--console"], "Invoke(login)"),
            (vec!["login", "--claudeai"], "Invoke(login)"),
            (vec!["login", "--email", "a@b.c"], "Invoke(login)"),
        ];

        let total = table.len();
        let mut failures = Vec::new();
        for (argv, want) in table {
            let owned: Vec<String> = argv.iter().map(|token| (*token).to_owned()).collect();
            let got = match parse_auth_args(&owned) {
                Ok(AuthVerb::NoVerb) => "NoVerb".to_owned(),
                Ok(AuthVerb::Help(None)) => "Help(None)".to_owned(),
                Ok(AuthVerb::Help(Some(verb))) => format!("Help(Some({verb}))"),
                Ok(AuthVerb::Invoke(invocation)) => format!("Invoke({})", invocation.verb),
                Err(error) => format!("Err({})", error.message()),
            };
            if got != *want {
                failures.push(format!(
                    "  auth {}\n    legacy: {want}\n    rust:   {got}",
                    argv.join(" ")
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {total} probe cases disagree with legacy:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    /// `candidate.length <= 1` skips one-character CANDIDATES. No `auth` argv
    /// reaches it — every candidate is a verb name or a long flag, all longer
    /// than one character — so it is called directly, with the values read off
    /// the real module. The second assertion is the discriminating one: a
    /// one-character candidate is not merely unsuggestable on its own, it is
    /// DROPPED from a set that also contains a good match, which is why `ab`
    /// against `[a, abc]` answers `abc` alone instead of the two-entry
    /// `(Did you mean one of …)` form. Without this test, deleting the skip is
    /// invisible: the mutation `drop_one_char_skip` measured RED=0 over the rest
    /// of the module.
    #[test]
    fn one_character_candidates_are_never_guessed() {
        assert_eq!(suggest_similar("ab", &["a"]), "");
        assert_eq!(
            suggest_similar("ab", &["a", "abc"]),
            "\n(Did you mean abc?)",
            "the short candidate is dropped from the set, not just un-winnable"
        );
        assert_eq!(suggest_similar("ab", &["abc"]), "\n(Did you mean abc?)");
        assert_eq!(suggest_similar("aa", &["a", "ab"]), "\n(Did you mean ab?)");
    }

    /// The parent listing, byte for byte. The probe records 338 bytes; the only
    /// difference is the program token, once, so the substituted form this CLI
    /// must print is 332 — `codeness-legacy` → `codeness` costs exactly 8 bytes.
    /// Golden text is generated from commander itself (`.loop/gen-golden.cjs`),
    /// never transcribed, so the padding widths cannot be quietly wrong.
    #[test]
    fn parent_help_bytes_match_legacy() {
        let parent: &str = concat!(
            "Usage: codeness auth [options] [command]\n",
            "\n",
            "Manage authentication\n",
            "\n",
            "Options:\n",
            "  -h, --help        Display help for command\n",
            "\n",
            "Commands:\n",
            "  help [command]    display help for command\n",
            "  login [options]   Sign in to your Anthropic account\n",
            "  logout            Log out from your Anthropic account\n",
            "  status [options]  Show authentication status\n",
        );
        // commander writes 332 bytes for `--help`
        assert_eq!(parent.len(), 332);
        assert_eq!(auth_parent_help(AUTH_PROGRAM_NAME), parent);
    }

    #[test]
    fn verb_help_bytes_match_legacy() {
        let status: &str = concat!(
            "Usage: codeness auth status [options]\n",
            "\n",
            "Show authentication status\n",
            "\n",
            "Options:\n",
            "  -h, --help  Display help for command\n",
            "  --json      Output as JSON (default)\n",
            "  --text      Output as human-readable text\n",
        );
        // commander writes 198 bytes for `status --help`
        assert_eq!(status.len(), 198);
        assert_eq!(
            AuthVerbSpec::find("status")
                .unwrap()
                .help_text(AUTH_PROGRAM_NAME),
            status
        );

        let login: &str = concat!(
            "Usage: codeness auth login [options]\n",
            "\n",
            "Sign in to your Anthropic account\n",
            "\n",
            "Options:\n",
            "  --claudeai       Use Claude subscription (default)\n",
            "  --console        Use Anthropic Console (API usage billing) instead of Claude\n",
            "                   subscription\n",
            "  --email <email>  Pre-populate email address on the login page\n",
            "  -h, --help       Display help for command\n",
            "  --sso            Force SSO login flow\n",
        );
        // commander writes 394 bytes for `login --help`
        assert_eq!(login.len(), 394);
        assert_eq!(
            AuthVerbSpec::find("login")
                .unwrap()
                .help_text(AUTH_PROGRAM_NAME),
            login
        );

        let logout: &str = concat!(
            "Usage: codeness auth logout [options]\n",
            "\n",
            "Log out from your Anthropic account\n",
            "\n",
            "Options:\n",
            "  -h, --help  Display help for command\n",
        );
        // commander writes 124 bytes for `logout --help`
        assert_eq!(logout.len(), 124);
        assert_eq!(
            AuthVerbSpec::find("logout")
                .unwrap()
                .help_text(AUTH_PROGRAM_NAME),
            logout
        );
    }

    /// The `suggestSimilar` table, in BOTH directions. The 14 SUGGEST rows and
    /// the 8 NO-SUGGEST rows are what the probes recorded, and the NO-SUGGEST
    /// half is the one that catches a wrong port: a renderer that always offers
    /// the closest candidate passes every SUGGEST row and fails these.
    #[test]
    fn suggestion_table_matches_legacy_in_both_directions() {
        let commands = ["login", "status", "logout", "help"];
        let suggest = [
            ("log-out", "\n(Did you mean logout?)"),
            ("logou", "\n(Did you mean logout?)"),
            ("stat2", "\n(Did you mean status?)"),
            ("log", "\n(Did you mean login?)"),
            ("hel", "\n(Did you mean help?)"),
            ("helpp", "\n(Did you mean help?)"),
            ("hepl", "\n(Did you mean help?)"),
            ("out", "\n(Did you mean logout?)"),
            ("login-", "\n(Did you mean login?)"),
            ("logi", "\n(Did you mean login?)"),
            ("stat", "\n(Did you mean status?)"),
        ];
        let none = [
            "xqz", "zzz", "st", "lst", "badverb", "helpstat", "LOGOUT", "STATUS", "",
        ];
        for (word, want) in suggest {
            assert_eq!(
                suggest_similar(word, &commands),
                want,
                "command {word:?} must suggest"
            );
        }
        for word in none {
            assert_eq!(
                suggest_similar(word, &commands),
                "",
                "command {word:?} must NOT suggest — legacy printed only the error line"
            );
        }
        // Option candidates carry `--`, because commander passes `option.long`
        // and `suggestSimilar` strips two characters from BOTH sides. Bare names
        // here produce nonsense like `(Did you mean --nsole?)`.
        let status = ["--help", "--json", "--text"];
        let login = ["--claudeai", "--console", "--email", "--help", "--sso"];
        assert_eq!(
            suggest_similar("--sso", &status),
            "\n(Did you mean --json?)",
            "status has no --sso, so this is a pure near-miss; --text is farther"
        );
        assert_eq!(suggest_similar("--console", &status), "");
        assert_eq!(suggest_similar("--te", &status), "\n(Did you mean --text?)");
        assert_eq!(
            suggest_similar("--h", &status),
            "",
            "`h`→`help` is distance 3 over length 4, so similarity 0.25 fails the              > 0.4 gate. NOT the `candidate.length <= 1` rule — that skips short              CANDIDATES, and `help` is four characters. See              `one_character_candidates_are_never_guessed` for the rule that does."
        );
        assert_eq!(
            suggest_similar("--json", &login),
            "\n(Did you mean --sso?)",
            "--sso is the ONLY qualifier at distance 2 (similarity 0.5); --help is \
             distance 4 over length 4, so similarity 0.0 and rejected outright"
        );
        assert_eq!(
            suggest_similar("--emai", &login),
            "\n(Did you mean --email?)"
        );
        assert_eq!(
            suggest_similar("--consol", &login),
            "\n(Did you mean --console?)"
        );
        assert_eq!(
            suggest_similar("--console=x", &login),
            "\n(Did you mean --console?)",
            "the whole `--console=x` token is the word, and it still lands on \
             --console at distance 2"
        );
        assert_eq!(suggest_similar("--manual", &login), "");
        assert_eq!(suggest_similar("--refresh-token", &login), "");
    }

    /// Multi-candidate ties use commander's `(Did you mean one of a, b?)` form.
    /// NO `auth` argv reaches this — with three verbs and two-or-five option
    /// candidates nothing ties at the same distance — so it is exercised on a
    /// synthetic set, because the alternative is that the branch is dead code
    /// with no test at all. The order is localeCompare, not candidate order, so
    /// the two spellings of the input must give the same answer.
    #[test]
    fn multi_tie_suggestion_uses_the_one_of_form() {
        assert_eq!(
            suggest_similar("aaab", &["aaac", "aaad"]),
            "\n(Did you mean one of aaac, aaad?)"
        );
        assert_eq!(
            suggest_similar("aaab", &["aaad", "aaac"]),
            "\n(Did you mean one of aaac, aaad?)",
            "candidate order does not decide the listing, sort does"
        );
        assert_eq!(
            suggest_similar("--aab", &["--aac", "--aad"]),
            "\n(Did you mean one of --aac, --aad?)",
            "the `--` comes back on every entry after the strip"
        );
    }

    /// The Rust-invented `log-out` alias is gone. This is the one case where the
    /// OLD behaviour was a working command, so the regression is not a typo
    /// message but a silently-different exit: dropping these bytes back to an
    /// alias makes `auth log-out` LOG THE USER OUT with rc 0, which is worse than
    /// a wrong help screen.
    #[test]
    fn log_out_is_not_a_verb_anymore() {
        assert!(AuthVerbSpec::find("log-out").is_none());
        let argv = vec!["log-out".to_owned()];
        match parse_auth_args(&argv) {
            Err(AuthParseError::UnknownCommand { name, suggestion }) => {
                assert_eq!(name, "log-out");
                assert_eq!(suggestion, "\n(Did you mean logout?)");
            }
            other => panic!("`auth log-out` must be an unknown command, got {other:?}"),
        }
    }

    /// `auth badverb --help` (stdout, rc 0) and `auth help badverb --help`
    /// (stderr, rc 1) print the SAME 332 bytes and differ only in stream and
    /// exit code. The recorded order is what this pins; a port that "fixes" the
    /// inconsistency by checking the help flag first makes both rc 0 and is wrong
    /// against legacy either way. The stream and the code themselves are checked
    /// on the real binary in `tests/cli_fixture.rs`, since `command()` exits.
    #[test]
    fn help_target_branch_outranks_the_help_flag_scan() {
        let argv = |tokens: &[&str]| -> Vec<String> {
            tokens.iter().map(|token| (*token).to_owned()).collect()
        };
        assert_eq!(
            parse_auth_args(&argv(&["badverb", "--help"])),
            Ok(AuthVerb::Help(None))
        );
        assert_eq!(
            parse_auth_args(&argv(&["help", "badverb", "--help"])),
            Ok(AuthVerb::NoVerb)
        );
        // `auth --help badverb` shows the scan running on an ARGUMENT-FREE tail:
        // `--help` is unknown-option material here, so the scan finds it and the
        // help wins over the unknown command that would otherwise be reported.
        assert_eq!(
            parse_auth_args(&argv(&["--help", "badverb"])),
            Ok(AuthVerb::Help(None))
        );
        // …while the same `badverb` with NO help token anywhere is an error.
        assert!(matches!(
            parse_auth_args(&argv(&["badverb"])),
            Err(AuthParseError::UnknownCommand { .. })
        ));
    }

    /// A value-taking option consumes `-h` as its value, which is why the help
    /// flag must not be a registered option in this parser. If it were, `--email`
    /// would report a missing value here instead of running the action, and the
    /// rc-0/232-byte legacy outcome would be lost.
    #[test]
    fn value_taking_option_eats_the_help_flag() {
        let argv = |tokens: &[&str]| -> Vec<String> {
            tokens.iter().map(|token| (*token).to_owned()).collect()
        };
        assert_eq!(
            parse_auth_args(&argv(&["login", "--email", "-h"])),
            Ok(AuthVerb::Invoke(AuthInvocation {
                verb: "login",
                raw: vec!["--email".to_owned(), "-h".to_owned()],
            }))
        );
        assert_eq!(
            parse_auth_args(&argv(&["login", "--email", "--help"])),
            Ok(AuthVerb::Invoke(AuthInvocation {
                verb: "login",
                raw: vec!["--email".to_owned(), "--help".to_owned()],
            }))
        );
        // …and `-h` FIRST, where the scan sees it before `--email` is reached, so
        // the missing value still outranks the help scan.
        assert_eq!(
            parse_auth_args(&argv(&["login", "-h", "--email"])),
            Err(AuthParseError::MissingOptionArgument {
                spec: "--email <email>".to_owned()
            })
        );
    }

    /// `raw` is what the action bodies receive, and the three that consume it
    /// still do their own scanning. `status --json --text` is legacy-permitted at
    /// the parse level (no conflict is declared), so the parser must NOT reject
    /// it — the action's own "cannot be combined" bail is a separate, older
    /// decision this port does not own.
    #[test]
    fn invoke_carries_the_verbs_own_tail_for_the_action() {
        let argv = |tokens: &[&str]| -> Vec<String> {
            tokens.iter().map(|token| (*token).to_owned()).collect()
        };
        match parse_auth_args(&argv(&["status", "--json", "--text"])) {
            Ok(AuthVerb::Invoke(invocation)) => {
                assert_eq!(invocation.verb, "status");
                assert_eq!(invocation.raw, vec!["--json", "--text"]);
            }
            other => panic!("expected an invocation, got {other:?}"),
        }
        match parse_auth_args(&argv(&["logout"])) {
            Ok(AuthVerb::Invoke(invocation)) => assert!(invocation.raw.is_empty()),
            other => panic!("expected an invocation, got {other:?}"),
        }
    }

    /// The parser has no side effects, so what `command()` does with each
    /// outcome is entirely a `cli_fixture` question — asserted on the real binary
    /// there (`auth_with_no_verb_prints_the_parent_help_on_stderr_and_exits_1`,
    /// `auth_help_reaches_the_ported_verb_table`). Pinned in-process only that the
    /// two help-bound outcomes are DISTINCT variants, because collapsing
    /// `NoVerb` into `Help(None)` would move 332 bytes from stderr to stdout and
    /// flip rc 1 to 0 with no other test noticing.
    #[test]
    fn no_verb_is_not_the_same_outcome_as_help() {
        let argv: Vec<String> = vec![];
        let bare = parse_auth_args(&argv).unwrap();
        let help = parse_auth_args(&["--help".to_owned()]).unwrap();
        assert_eq!(bare, AuthVerb::NoVerb);
        assert_eq!(help, AuthVerb::Help(None));
        assert_ne!(bare, help);
    }

    /// The authorize URL must reach the opener as ONE literal argument.
    ///
    /// The Windows arm used to run `cmd /C start "" <url>`, and `cmd`
    /// re-parses the line itself: the URL was cut at the first `&` and every
    /// later parameter was executed as a command name, so `setup-token` opened
    /// nothing and then waited forever on a callback that could not arrive.
    /// The port is Windows-only, so `rundll32` is the sole opener; the test
    /// pins both the invariant ("no shell in the chain, URL intact") and the
    /// exact program, because no other platform arm is left to excuse drift.
    #[test]
    fn browser_open_passes_the_whole_url_as_one_argument_with_no_shell() {
        let url = "http://127.0.0.1:1/x?client_id=A&response_type=B&redirect_uri=C";
        let (program, args) = browser_command(url);
        assert_eq!(program, "rundll32", "the Windows arm is the only opener");
        assert!(
            program != "cmd" && program != "powershell",
            "routing through a shell re-splits the URL at each '&': got {program}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some(url),
            "the URL must survive intact as a single argument"
        );
        assert_eq!(
            args.iter().filter(|arg| arg.contains("client_id")).count(),
            1,
            "the query must not be fragmented: {args:?}"
        );
    }

    /// Every environment variable this module's code (and the provenance port
    /// below) can observe. A test that touches any auth entry point must hold
    /// `env_guard()` *and* a `scrub_env()` guard for the whole call, so the
    /// assertions describe the code under test rather than the host shell.
    /// The suite ran red on a host exporting `ANTHROPIC_API_KEY` /
    /// `CLAUDE_CONFIG_DIR` until this was enforced (2026-10-15, round 12
    /// "host-env leak").
    const AUTH_TEST_ENV: &[&str] = &[
        "CODENESS_CONFIG_DIR",
        "CLAUDE_CONFIG_DIR",
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "DOGE_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
        "CLAUDE_CODE_OAUTH_SCOPES",
        "CLAUDE_CODE_OAUTH_CLIENT_ID",
        "CLAUDE_CODE_OAUTH_TOKEN_URL",
        "CLAUDE_CODE_OAUTH_API_BASE_URL",
        "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
        "CLAUDE_CODE_OAUTH_REDIRECT_URI",
        "CLAUDE_CODE_ACCOUNT_UUID",
        "CLAUDE_CODE_USER_EMAIL",
        "CLAUDE_CODE_ORGANIZATION_UUID",
        "CLAUDE_CODE_SIMPLE",
        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
        "CLAUDE_CODE_USE_COWORK_PLUGINS",
        "USE_LOCAL_OAUTH",
        "USE_STAGING_OAUTH",
        "USER_TYPE",
        "COO_RUNNING_ON_HOMESPACE",
        "CI",
        "NODE_ENV",
        "CODENESS_TEST_AUTH_KEY",
        "CODENESS_UNUSED_PROFILE_KEY",
        // `auth status --text`'s property table
        // (`src/utils/status.tsx:240-353`).
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "ANTHROPIC_BASE_URL",
        "BEDROCK_BASE_URL",
        "VERTEX_BASE_URL",
        "ANTHROPIC_VERTEX_PROJECT_ID",
        "ANTHROPIC_FOUNDRY_BASE_URL",
        "ANTHROPIC_FOUNDRY_RESOURCE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "CLOUD_ML_REGION",
        "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
        "CLAUDE_CODE_SKIP_VERTEX_AUTH",
        "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "NODE_EXTRA_CA_CERTS",
        "CLAUDE_CODE_CLIENT_CERT",
        "CLAUDE_CODE_CLIENT_KEY",
        "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
        "IS_DEMO",
    ];

    struct ScrubbedEnv {
        saved: Vec<(&'static str, Option<OsString>)>,
    }

    /// Remove every variable in [`AUTH_TEST_ENV`] and restore the host values
    /// on drop. Take it *after* `env_guard()` so mutations serialize with the
    /// other env tests, and declare it before any test-local `set_var` so the
    /// host value is restored last.
    fn scrub_env() -> ScrubbedEnv {
        // SAFETY: process-global mutation, serialized by `env_guard()` — every
        // caller holds the process-wide environment lock for the whole scope of the
        // returned guard, so no other test in this module observes a torn
        // environment.
        let saved = AUTH_TEST_ENV
            .iter()
            .map(|name| (*name, env::var_os(name)))
            .collect();
        unsafe {
            for name in AUTH_TEST_ENV {
                env::remove_var(name);
            }
        }
        ScrubbedEnv { saved }
    }

    impl Drop for ScrubbedEnv {
        fn drop(&mut self) {
            // SAFETY: same serialization argument as `scrub_env`; this runs
            // while the caller's `env_guard` is still alive (declared first,
            // dropped last), and also unwinds correctly after a test panic so
            // the host shell is never left edited.
            unsafe {
                for (name, value) in &self.saved {
                    match value {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
            }
        }
    }

    fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        crate::test_support::process_env_guard()
    }

    fn with_config_dir<T>(dir: &Path, run: impl FnOnce() -> T) -> T {
        TEST_CONFIG_DIR.with(|value| {
            let old = value.replace(Some(dir.to_path_buf()));
            let result = run();
            value.replace(old);
            result
        })
    }

    fn restore_env(name: &str, old: Option<OsString>) {
        // SAFETY: test-local mutation under `env_guard()` serialization; the
        // caller restores the previous value it snapshotted.
        match old {
            Some(value) => unsafe { env::set_var(name, value) },
            None => unsafe { env::remove_var(name) },
        }
    }

    /// Byte-for-byte legacy `auth status --json` for the measured
    /// `ANTHROPIC_AUTH_TOKEN` case (`auth.ts:293-317`): three keys only, in
    /// insertion order, with the legacy API-provider spelling. The four
    /// Rust-only diagnostic keys must not appear.
    #[test]
    fn auth_status_json_matches_legacy_env_oauth_token_bytes() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        unsafe { env::set_var("ANTHROPIC_AUTH_TOKEN", "env-oauth-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        let json = legacy_auth_status_json(&status).unwrap();
        assert_eq!(
            json,
            "{\n  \"loggedIn\": true,\n  \"authMethod\": \"oauth_token\",\n  \"apiProvider\": \"firstParty\"\n}\n"
        );
        for key in [
            "oauthTokenSource",
            "oauthSupported",
            "persistentCredentials",
            "configDir",
        ] {
            assert!(
                !json.contains(key),
                "Rust-only key {key} must not reach legacy auth status JSON: {json}"
            );
        }
    }

    /// An OAuth token wins over an API key that also sits in the environment,
    /// so legacy's `getApiKeySource()` stays null and the JSON keeps three
    /// keys. Measured on the re-audit host, where both were set (Rust used to
    /// add `apiKeySource`, 122 B against legacy's 85 B).
    #[test]
    fn auth_status_json_omits_api_key_source_under_an_oauth_token() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            env::set_var("ANTHROPIC_AUTH_TOKEN", "env-oauth-secret");
            env::set_var("ANTHROPIC_API_KEY", "env-api-key");
        }
        let status = with_config_dir(dir.path(), inspect).unwrap();
        let json = legacy_auth_status_json(&status).unwrap();
        assert_eq!(
            json,
            "{\n  \"loggedIn\": true,\n  \"authMethod\": \"oauth_token\",\n  \"apiProvider\": \"firstParty\"\n}\n"
        );
    }

    /// The `apiProvider` value is `getAPIProvider()`'s
    /// (`src/utils/model/providers.ts:6-14`) `CLAUDE_CODE_USE_*` ladder, not
    /// the Rust `api_format`; third-party mode also makes legacy's
    /// `loggedIn` true regardless of a resolvable credential.
    #[test]
    fn auth_status_json_uses_legacy_provider_ladder() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        unsafe { env::set_var("CLAUDE_CODE_USE_BEDROCK", "1") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        let json = legacy_auth_status_json(&status).unwrap();
        assert_eq!(
            json,
            "{\n  \"loggedIn\": true,\n  \"authMethod\": \"third_party\",\n  \"apiProvider\": \"bedrock\"\n}\n"
        );
    }

    /// The claude.ai arm is the one legacy mode that adds account keys, each
    /// nullable (`auth.ts:309-314`).
    #[test]
    fn auth_status_json_claude_ai_arm_carries_account_keys() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let record = serde_json::json!({
            "accessToken": "stored-secret",
            "expiresAt": now_ms + 3_600_000,
            "scopes": ["user:inference"],
            "subscriptionType": "max",
            "account": {
                "accountUuid": "acct-1",
                "emailAddress": "subscriber@example.com",
                "organizationUuid": "org-1",
                "organizationName": "Acme"
            }
        });
        fs::write(dir.path().join("oauth.json"), record.to_string()).unwrap();
        // Both calls read the config dir (inspect for the method/tier,
        // legacy_auth_status_json for the account envelope), exactly as
        // status_command does in production.
        let (status, json) = with_config_dir(dir.path(), || {
            let status = inspect().unwrap();
            let json = legacy_auth_status_json(&status).unwrap();
            (status, json)
        });
        assert_eq!(status.auth_method, "stored_credentials");
        assert_eq!(
            json,
            concat!(
                "{\n",
                "  \"loggedIn\": true,\n",
                "  \"authMethod\": \"claude.ai\",\n",
                "  \"apiProvider\": \"firstParty\",\n",
                "  \"email\": \"subscriber@example.com\",\n",
                "  \"orgId\": \"org-1\",\n",
                "  \"orgName\": \"Acme\",\n",
                "  \"subscriptionType\": \"max\"\n",
                "}\n"
            )
        );
        assert!(!json.contains("stored-secret"));
    }

    #[test]
    fn status_uses_current_profile_env_without_exposing_secret() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"current_provider_id":"proxy","providers":[{"id":"proxy","api_format":"openai_responses","api_key_env":"CODENESS_TEST_AUTH_KEY"}]}"#,
        )
        .unwrap();
        let old = env::var_os("CODENESS_TEST_AUTH_KEY");
        unsafe { env::set_var("CODENESS_TEST_AUTH_KEY", "super-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CODENESS_TEST_AUTH_KEY", old);
        assert!(status.logged_in);
        assert_eq!(status.auth_method, "api_key");
        assert_eq!(status.api_provider, "openai_responses");
        assert_eq!(
            status.api_key_source.as_deref(),
            Some("CODENESS_TEST_AUTH_KEY")
        );
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("super-secret"));
    }

    #[test]
    fn oauth_env_is_supported_without_exposing_secret() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let old = env::var_os("CLAUDE_CODE_OAUTH_TOKEN");
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "oauth-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CLAUDE_CODE_OAUTH_TOKEN", old);
        assert!(status.logged_in);
        assert!(status.oauth_supported);
        assert_eq!(status.auth_method, "oauth_token");
        assert_eq!(
            status.oauth_token_source.as_deref(),
            Some("CLAUDE_CODE_OAUTH_TOKEN")
        );
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("oauth-secret")
        );
    }

    #[test]
    fn oauth_token_endpoints_require_tls_except_localhost() {
        assert!(validate_oauth_endpoint("https://platform.claude.com/v1/oauth/token").is_ok());
        assert!(validate_oauth_endpoint("http://localhost:4312/token").is_ok());
        assert!(validate_oauth_endpoint("http://127.0.0.1:4312/token").is_ok());
        for value in [
            "http://oauth.example.test/token",
            "ftp://oauth.example.test/token",
            "https://user:secret@oauth.example.test/token",
            "https://oauth.example.test/token?redirect=elsewhere",
            "https://oauth.example.test/token#fragment",
        ] {
            assert!(
                validate_oauth_endpoint(value).is_err(),
                "endpoint should be rejected: {value}"
            );
        }
    }

    #[test]
    fn expired_persistent_oauth_is_not_reported_as_logged_in() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        fs::write(
            dir.path().join("oauth.json"),
            serde_json::json!({
                "access_token": "expired-secret",
                "expires_at": 1,
                "scopes": ["user:inference"]
            })
            .to_string(),
        )
        .unwrap();
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(!status.logged_in);
        assert!(!status.persistent_credentials);
        assert_eq!(status.auth_method, "none");
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("expired-secret")
        );
    }

    /// `isOAuthTokenExpired` (`src/services/oauth/client.ts:344-353`) is the
    /// legacy predicate the refresh path gates on, and it is **not** the same
    /// predicate `auth status` uses: it counts a token expired five minutes
    /// BEFORE its stated expiry (`expiresWithBuffer = now + bufferTime;
    /// expiresWithBuffer >= expiresAt`) so an in-flight request never races the
    /// boundary. `oauth_expired` (the status predicate) has no buffer, and the
    /// two live side by side in this module — before this test nothing named
    /// `oauth_expired_with_buffer` at all, so deleting the buffer or the
    /// `>=` boundary would have stayed green.
    #[test]
    fn oauth_expiry_buffer_matches_legacy_is_o_auth_token_expired() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // No stated expiry: legacy's `expiresAt === null` arm returns false.
        assert!(!oauth_expired_with_buffer(None));
        assert!(!oauth_expired(Some(now + 3_600)));
        // Comfortably in the future is not expired on either predicate.
        assert!(!oauth_expired_with_buffer(Some(now + 3_600)));
        assert!(!oauth_expired_with_buffer(Some(now + 301)));
        // 60 s from now is still VALID by the unbuffered status predicate and
        // EXPIRED by the refresh predicate: that difference is the whole point.
        assert!(!oauth_expired(Some(now + 60)));
        assert!(oauth_expired_with_buffer(Some(now + 60)));
        // The boundary is inclusive (`>=`), so exactly buffer-many seconds out
        // already counts as expired.
        assert!(oauth_expired_with_buffer(Some(
            now + OAUTH_EXPIRY_BUFFER_SECS
        )));
        assert!(!oauth_expired_with_buffer(Some(
            now + OAUTH_EXPIRY_BUFFER_SECS + 1
        )));
        // An already-past expiry is expired on both.
        assert!(oauth_expired(Some(1)));
        assert!(oauth_expired_with_buffer(Some(1)));
        // The two constants are legacy's 5 minutes and are not interchangeable
        // with any other duration in this module.
        assert_eq!(OAUTH_EXPIRY_BUFFER_SECS, 5 * 60);
    }

    /// The local (no-network) arms of `refresh_stored_oauth`, which is the
    /// port of `handleOAuth401Error` (`src/utils/auth.ts:1364-1396`) and had
    /// **no test at all**. Each branch below decides whether a 401 burns a
    /// refresh or is reported to the caller, and every one of them returns
    /// before the token POST, so they are provable without a listener.
    ///
    /// Arm 2 (adopt another process's token) and arm 5's race-recovery sibling
    /// are the two that carry real consequences: they are what keeps two
    /// concurrent CC processes from each exchanging the same refresh token.
    #[test]
    fn refresh_stored_oauth_local_arms_decide_without_a_network_call() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let write = |dir: &Path, record: serde_json::Value| {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("oauth.json"), record.to_string()).unwrap();
        };

        // 1. Nothing stored at all (the env-var/API-key session, or a fresh
        //    install): legacy returns false at `:1384-1386`.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            refresh_stored_oauth(empty.path(), "the-failed-token").unwrap(),
            None
        );

        // 2. Storage holds a DIFFERENT token than the one that failed: another
        //    process already refreshed, so the fresh one is adopted with no
        //    exchange (`:1388-1392`). The returned expiry is passed through
        //    untouched, which is what the transport re-arms its timer from.
        let adopted = tempfile::tempdir().unwrap();
        write(
            adopted.path(),
            serde_json::json!({
                "access_token": "already-refreshed",
                "refresh_token": "r1",
                "expires_at": now + 3_600,
                "scopes": ["user:inference"],
            }),
        );
        assert_eq!(
            refresh_stored_oauth(adopted.path(), "the-failed-token").unwrap(),
            Some(RefreshedCredential {
                access_token: "already-refreshed".to_owned(),
                expires_at: Some(now + 3_600),
            })
        );

        // 3a. Same token, no refresh token: nothing to exchange (`:1468-1474`).
        let no_refresh = tempfile::tempdir().unwrap();
        write(
            no_refresh.path(),
            serde_json::json!({
                "access_token": "the-failed-token",
                "expires_at": 1,
                "scopes": ["user:inference"],
            }),
        );
        assert_eq!(
            refresh_stored_oauth(no_refresh.path(), "the-failed-token").unwrap(),
            None
        );

        // 3b. Same token, refresh token present but NOT a Claude.ai inference
        //     scope: legacy refuses because the refresh mechanism is
        //     subscriber-only (`:1468-1474`, `shouldUseClaudeAIAuth`).
        let console_token = tempfile::tempdir().unwrap();
        write(
            console_token.path(),
            serde_json::json!({
                "access_token": "the-failed-token",
                "refresh_token": "r1",
                "expires_at": 1,
                "scopes": ["org:create_api_key", "user:profile"],
            }),
        );
        assert_eq!(
            refresh_stored_oauth(console_token.path(), "the-failed-token").unwrap(),
            None
        );

        // 4. Same token, inference scope, but the LOCAL CLOCK says it still has
        //    more than the 5-minute buffer left. Legacy keeps this check even in
        //    force mode (`:1476-1486`) so a server-side rejection of a
        //    locally-fresh token does not burn a refresh — and this arm is
        //    exactly where `oauth_expired_with_buffer` is load-bearing. A token
        //    an hour out returns None instead of posting.
        let still_fresh = tempfile::tempdir().unwrap();
        write(
            still_fresh.path(),
            serde_json::json!({
                "access_token": "the-failed-token",
                "refresh_token": "r1",
                "expires_at": now + 3_600,
                "scopes": ["user:inference"],
            }),
        );
        assert_eq!(
            refresh_stored_oauth(still_fresh.path(), "the-failed-token").unwrap(),
            None
        );

        // 5. A record with no `expires_at` at all reads as never-expired on the
        //    buffered predicate (legacy's `expiresAt === null` arm), so it also
        //    returns before the POST.
        let no_expiry = tempfile::tempdir().unwrap();
        write(
            no_expiry.path(),
            serde_json::json!({
                "access_token": "the-failed-token",
                "refresh_token": "r1",
                "scopes": ["user:inference"],
            }),
        );
        assert_eq!(
            refresh_stored_oauth(no_expiry.path(), "the-failed-token").unwrap(),
            None
        );
    }

    #[test]
    fn the_refresh_lock_file_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let first = acquire_refresh_file_lock(dir.path(), std::time::Duration::ZERO)
            .expect("the first acquisition takes the lock");
        assert!(
            acquire_refresh_file_lock(dir.path(), std::time::Duration::ZERO).is_none(),
            "a second handle must not acquire the held lock"
        );
        drop(first);
        let third = acquire_refresh_file_lock(dir.path(), std::time::Duration::ZERO)
            .expect("dropping the holder releases the lock for the next process");
        drop(third);
    }

    /// A loopback token/profile endpoint that counts token exchanges. It lets
    /// the lock tests prove "no second refresh happened" by assertion rather
    /// than by timing.
    struct CountingOauthServer {
        base_url: String,
        posts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl CountingOauthServer {
        fn start() -> Self {
            use std::io::{Read as _, Write as _};
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let address = listener.local_addr().expect("local address");
            let posts = std::sync::Arc::new(AtomicUsize::new(0));
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let handle = {
                let posts = std::sync::Arc::clone(&posts);
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream
                                    .set_read_timeout(Some(std::time::Duration::from_secs(2)));
                                let mut request = Vec::new();
                                let mut chunk = [0u8; 1024];
                                while request.len() < 16 * 1024 {
                                    match stream.read(&mut chunk) {
                                        Ok(0) => break,
                                        Ok(size) => {
                                            request.extend_from_slice(&chunk[..size]);
                                            if request.windows(2).any(|window| window == b"\r\n") {
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                let request = String::from_utf8_lossy(&request);
                                let body = if request.starts_with("POST ")
                                    && request.contains("/v1/oauth/token")
                                {
                                    posts.fetch_add(1, Ordering::SeqCst);
                                    r#"{"access_token":"minted-token","refresh_token":"minted-refresh","expires_in":3600,"scope":"user:inference"}"#
                                } else {
                                    // Profile and roles endpoints.
                                    "{}"
                                };
                                let _ = write!(
                                    stream,
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                            }
                            Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(std::time::Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                base_url: format!("http://{address}"),
                posts,
                stop,
                handle: Some(handle),
            }
        }

        fn posts(&self) -> usize {
            self.posts.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for CountingOauthServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn write_oauth_for_lock_test(dir: &Path, access_token: &str, expires_at: u64) {
        // Atomic replacement, like the production persist: a reader either sees
        // the old record or the new one, never a truncated JSON file.
        crate::fs_atomic::write_atomic(
            &dir.join("oauth.json"),
            serde_json::json!({
                "access_token": access_token,
                "refresh_token": "old-refresh",
                "expires_at": expires_at,
                "scopes": ["user:inference"],
            })
            .to_string()
            .as_bytes(),
            &crate::fs_atomic::WriteOptions::default(),
        )
        .unwrap();
    }

    /// A second handle holding the cross-process lock stands in for another
    /// process that refreshed while this one waited. When the holder persists
    /// the new token and releases the lock, the waiter must adopt it under the
    /// lock instead of posting the old refresh token a second time (the CAS
    /// re-read is what refuses to overwrite the newer token).
    #[test]
    fn a_lock_waiter_adopts_the_token_the_holder_persisted() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let server = CountingOauthServer::start();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{}/v1/oauth/token", server.base_url),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &server.base_url);
        }
        let dir = tempfile::tempdir().unwrap();
        write_oauth_for_lock_test(dir.path(), "old-token", 1);

        // The peer process's critical section.
        let held = acquire_refresh_file_lock(dir.path(), std::time::Duration::ZERO)
            .expect("the peer acquires the lock");
        let path = dir.path().to_path_buf();
        let waiter = std::thread::spawn(move || refresh_stored_oauth(&path, "old-token"));

        // Give the waiter time to pass its pre-lock reads and block on the
        // file lock, then complete the peer's refresh and release it.
        std::thread::sleep(std::time::Duration::from_millis(150));
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3_600;
        write_oauth_for_lock_test(dir.path(), "new-token", future);
        drop(held);

        let credential = waiter
            .join()
            .expect("waiter thread")
            .expect("refresh succeeds")
            .expect("the waiter receives a credential");
        assert_eq!(credential.access_token, "new-token");
        assert_eq!(
            server.posts(),
            0,
            "the waiter must adopt the stored token, not exchange the refresh token again"
        );
    }

    /// When the lock wait expires, refresh continues unsynchronized exactly as
    /// before the file lock existed. The CAS re-read after the timeout is the
    /// remaining correctness backstop: a token another process wrote while the
    /// lock was held is adopted instead of being overwritten, and no second
    /// exchange is posted.
    #[test]
    fn lock_timeout_degrades_to_the_cas_re_read() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let server = CountingOauthServer::start();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{}/v1/oauth/token", server.base_url),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &server.base_url);
        }
        let dir = tempfile::tempdir().unwrap();
        write_oauth_for_lock_test(dir.path(), "old-token", 1);

        let held = acquire_refresh_file_lock(dir.path(), std::time::Duration::ZERO)
            .expect("the peer acquires the lock");
        let path = dir.path().to_path_buf();
        // Short wait: this caller times out while the peer still holds the
        // lock, which is the degradation arm.
        let waiter = std::thread::spawn(move || {
            refresh_stored_oauth_with_wait(
                &path,
                "old-token",
                std::time::Duration::from_millis(400),
            )
        });
        // The peer persists its token before the waiter's timeout expires.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3_600;
        write_oauth_for_lock_test(dir.path(), "new-token", future);

        let credential = waiter
            .join()
            .expect("waiter thread")
            .expect("refresh succeeds")
            .expect("the CAS re-read yields the peer's credential");
        assert_eq!(credential.access_token, "new-token");
        drop(held);
        assert_eq!(
            server.posts(),
            0,
            "an expired lock must not turn into a duplicate exchange"
        );
    }

    /// 16 concurrent refreshers of the same expired credential must produce
    /// exactly one token POST, and every caller must come away with the token
    /// that POST minted. The losers are not supposed to fail (or post a second
    /// refresh token): they re-read under the per-config-dir single-flight lock
    /// and adopt the winner's record.
    ///
    /// A tiny loopback server stands in for both the token endpoint and the
    /// profile/roles endpoints `attach_profile_and_roles` dials, so no request
    /// leaves the machine. The POST counter is the assertion: the legacy
    /// cross-process arms alone would let all 16 exchange the same refresh
    /// token.
    #[test]
    fn concurrent_refreshes_share_one_token_post() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("oauth.json"),
            serde_json::json!({
                "access_token": "old-token",
                "refresh_token": "old-refresh",
                "expires_at": 1,
                "scopes": ["user:inference"],
            })
            .to_string(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let posts = Arc::clone(&posts);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Accepted sockets may inherit the listener's
                            // non-blocking mode; a request read must not see
                            // `WouldBlock` and be mistaken for an empty GET.
                            let _ = stream.set_nonblocking(false);
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                            // Read through the end of the request line; the
                            // method and path are all this fixture needs.
                            let mut request = Vec::new();
                            let mut chunk = [0u8; 1024];
                            while request.len() < 16 * 1024 {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(size) => {
                                        request.extend_from_slice(&chunk[..size]);
                                        if request.windows(2).any(|window| window == b"\r\n") {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let request = String::from_utf8_lossy(&request);
                            let body = if request.starts_with("POST ")
                                && request.contains("/v1/oauth/token")
                            {
                                posts.fetch_add(1, Ordering::SeqCst);
                                r#"{"access_token":"new-token","refresh_token":"new-refresh","expires_in":3600,"scope":"user:inference"}"#
                            } else {
                                // `/api/oauth/profile` and the roles endpoint:
                                // an empty object is accepted and derives nothing.
                                "{}"
                            };
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                        }
                        Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let old_url = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        let old_base = env::var_os("CLAUDE_CODE_OAUTH_API_BASE_URL");
        // SAFETY: process-global mutation serialized by `env_guard()` and
        // restored below after every worker thread has joined.
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("http://{address}/v1/oauth/token"),
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_API_BASE_URL",
                format!("http://{address}"),
            );
        }

        let barrier = Arc::new(Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let path = dir.path().to_path_buf();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    refresh_stored_oauth(&path, "old-token")
                })
            })
            .collect();
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("refresh thread"))
            .collect();

        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_url);
        restore_env("CLAUDE_CODE_OAUTH_API_BASE_URL", old_base);

        assert_eq!(
            posts.load(Ordering::SeqCst),
            1,
            "single-flight must collapse 16 callers into one token POST"
        );
        for result in results {
            let credential = result
                .expect("every caller must succeed")
                .expect("every caller must receive the refreshed token");
            assert_eq!(credential.access_token, "new-token");
        }
        let stored = read_stored_oauth(dir.path()).unwrap();
        assert_eq!(stored.access_token, "new-token");
    }

    #[test]
    fn file_descriptor_alone_is_not_logged_in_for_rust_provider() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let old = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR");
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "3") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", old);
        assert!(!status.logged_in);
        assert_eq!(status.auth_method, "none");
        assert_eq!(status.oauth_token_source, None);
    }

    #[test]
    fn legacy_camelcase_oauth_with_ms_expiry_and_bom_loads() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        // Legacy OAuthTokens shape: camelCase, expiresAt in milliseconds,
        // scopes as a space-joined string, plus a UTF-8 BOM.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let record = serde_json::json!({
            "accessToken": "legacy-secret",
            "refreshToken": "legacy-refresh",
            "expiresAt": now_ms + 3_600_000,
            "scopes": "user:profile user:inference"
        });
        fs::write(dir.path().join("oauth.json"), format!("\u{feff}{record}")).unwrap();
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(status.logged_in);
        assert!(status.persistent_credentials);
        assert_eq!(status.auth_method, "stored_credentials");
        // A Rust-native record (no subscriptionType key) surfaces no tier.
        assert_eq!(status.subscription_type, None);
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("subscriptionType"));
        assert!(!json.contains("legacy-secret"));
        assert!(!json.contains("legacy-refresh"));
    }

    #[test]
    fn status_surfaces_subscription_type_for_stored_credentials() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        // Legacy-shaped (camelCase) record carrying a subscription tier.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let record = serde_json::json!({
            "accessToken": "tier-secret",
            "refreshToken": "tier-refresh",
            "expiresAt": now_ms + 3_600_000,
            "scopes": "user:profile user:inference",
            "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_20x"
        });
        fs::write(dir.path().join("oauth.json"), record.to_string()).unwrap();
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(status.logged_in);
        assert_eq!(status.auth_method, "stored_credentials");
        // Legacy `auth status --json` emits the tier for the claude.ai arm.
        assert_eq!(status.subscription_type.as_deref(), Some("max"));
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("\"subscriptionType\":\"max\""));
        // No credential contents leak alongside the non-secret tier.
        assert!(!json.contains("tier-secret"));
        assert!(!json.contains("tier-refresh"));
    }

    #[test]
    fn status_omits_subscription_type_for_env_oauth_token() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        // A stale record carrying a tier beside an env OAuth token: the env
        // token wins the auth-method race, so no tier is surfaced — legacy
        // builds env-token records with subscriptionType: null.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let record = serde_json::json!({
            "access_token": "stale-secret",
            "expires_at": now_ms / 1000 + 3600,
            "scopes": ["user:inference"],
            "subscription_type": "max"
        });
        fs::write(dir.path().join("oauth.json"), record.to_string()).unwrap();
        let old = env::var_os("CLAUDE_CODE_OAUTH_TOKEN");
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "env-oauth-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CLAUDE_CODE_OAUTH_TOKEN", old);
        assert!(status.logged_in);
        assert_eq!(status.auth_method, "oauth_token");
        assert_eq!(status.subscription_type, None);
    }

    #[test]
    fn status_omits_subscription_type_for_api_key_and_none() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let record = serde_json::json!({
            "access_token": "stale-secret",
            "expires_at": now_ms / 1000 + 3600,
            "scopes": ["user:inference"],
            "subscription_type": "pro"
        });
        fs::write(dir.path().join("oauth.json"), record.to_string()).unwrap();
        // API-key session: legacy's isAnthropicAuthEnabled nulls the tier.
        let old = env::var_os("CODENESS_API_KEY");
        unsafe { env::set_var("CODENESS_API_KEY", "api-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CODENESS_API_KEY", old);
        assert_eq!(status.auth_method, "api_key");
        assert_eq!(status.subscription_type, None);
        // Not logged in at all (expired record, nothing in env).
        let record = serde_json::json!({
            "access_token": "expired-secret",
            "expires_at": 1,
            "scopes": ["user:inference"],
            "subscription_type": "pro"
        });
        fs::write(dir.path().join("oauth.json"), record.to_string()).unwrap();
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert_eq!(status.auth_method, "none");
        assert_eq!(status.subscription_type, None);
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("subscriptionType"));
    }

    // ---- `auth status --text`: the legacy property table
    // (`src/cli/handlers/auth.ts:262-292`, builders at
    // `src/utils/status.tsx:200-353`).

    fn text_status(
        auth_method: &str,
        oauth_token_source: Option<&str>,
        api_key_source: Option<&str>,
    ) -> AuthStatus {
        AuthStatus {
            logged_in: true,
            auth_method: auth_method.to_owned(),
            api_provider: "anthropic".to_owned(),
            api_key_source: api_key_source.map(str::to_owned),
            oauth_token_source: oauth_token_source.map(str::to_owned),
            subscription_type: None,
            oauth_supported: true,
            persistent_credentials: auth_method == "stored_credentials",
            config_dir: String::new(),
        }
    }

    fn stored_subscriber(subscription_type: Option<&str>) -> StoredOAuth {
        StoredOAuth {
            access_token: "status-text-secret".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            subscription_type: subscription_type.map(str::to_owned),
            rate_limit_tier: None,
            account: Some(OauthAccountInfo {
                account_uuid: "account-uuid".to_owned(),
                email_address: "person@example.com".to_owned(),
                organization_name: Some("Acme Org".to_owned()),
                ..Default::default()
            }),
        }
    }

    #[derive(Debug, Deserialize)]
    struct AuthTextOracleRow {
        case: String,
        expected_lines: Vec<String>,
    }

    /// The scripted inputs behind one captured oracle row, mirroring the
    /// account info `getAccountInformation()` would return for that scenario.
    fn auth_text_oracle_fixture(
        case: &str,
    ) -> (Vec<(&'static str, &'static str)>, Option<TextAccountInfo>) {
        let account = |subscription: Option<&str>,
                       token_source: Option<&str>,
                       api_key_source: Option<&str>| {
            Some(TextAccountInfo {
                subscription: subscription.map(str::to_owned),
                token_source: token_source.map(str::to_owned),
                api_key_source: api_key_source.map(str::to_owned),
                ..Default::default()
            })
        };
        match case {
            "first-party-oauth" => (
                vec![],
                Some(TextAccountInfo {
                    subscription: Some("Claude Max".to_owned()),
                    organization: Some("Acme Org".to_owned()),
                    email: Some("person@example.com".to_owned()),
                    ..Default::default()
                }),
            ),
            "first-party-oauth-demo-mode" => (
                vec![("IS_DEMO", "1")],
                Some(TextAccountInfo {
                    subscription: Some("Claude Max".to_owned()),
                    organization: Some("Acme Org".to_owned()),
                    email: Some("person@example.com".to_owned()),
                    ..Default::default()
                }),
            ),
            "first-party-api-key" => (
                vec![("DOGE_API_KEY", "sk-ant-probe")],
                account(None, Some("none"), Some("ANTHROPIC_API_KEY")),
            ),
            "bedrock-default-region" => (vec![("CLAUDE_CODE_USE_BEDROCK", "1")], None),
            "bedrock-full" => (
                vec![
                    ("CLAUDE_CODE_USE_BEDROCK", "1"),
                    ("BEDROCK_BASE_URL", "https://bedrock.example.test"),
                    ("AWS_REGION", "us-west-2"),
                    ("AWS_DEFAULT_REGION", "eu-west-1"),
                    ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "true"),
                ],
                None,
            ),
            "vertex-default-region" => (vec![("CLAUDE_CODE_USE_VERTEX", "1")], None),
            "vertex-full" => (
                vec![
                    ("CLAUDE_CODE_USE_VERTEX", "1"),
                    ("VERTEX_BASE_URL", "https://vertex.example.test"),
                    ("ANTHROPIC_VERTEX_PROJECT_ID", "project-123"),
                    ("CLOUD_ML_REGION", "us-central1"),
                    ("CLAUDE_CODE_SKIP_VERTEX_AUTH", "yes"),
                ],
                None,
            ),
            "foundry-full" => (
                vec![
                    ("CLAUDE_CODE_USE_FOUNDRY", "1"),
                    ("ANTHROPIC_FOUNDRY_BASE_URL", "https://foundry.example.test"),
                    ("ANTHROPIC_FOUNDRY_RESOURCE", "resource-abc"),
                    ("CLAUDE_CODE_SKIP_FOUNDRY_AUTH", "on"),
                ],
                None,
            ),
            "proxy-without-credentials" => (
                vec![("HTTPS_PROXY", "http://proxy.example.test:8080")],
                account(None, Some("none"), None),
            ),
            "proxy-and-mtls" => (
                vec![
                    ("ANTHROPIC_BASE_URL", "https://api.example.test"),
                    ("HTTPS_PROXY", "http://proxy.example.test:8080"),
                    (
                        "NODE_EXTRA_CA_CERTS",
                        "target/auth-status-text-oracle/extra-ca.pem",
                    ),
                    (
                        "CLAUDE_CODE_CLIENT_CERT",
                        "target/auth-status-text-oracle/client-cert.pem",
                    ),
                    (
                        "CLAUDE_CODE_CLIENT_KEY",
                        "target/auth-status-text-oracle/client-key.pem",
                    ),
                ],
                account(None, Some("CLAUDE_CODE_OAUTH_TOKEN"), None),
            ),
            "unauthenticated" => (vec![], account(None, Some("none"), None)),
            other => panic!("oracle case {other} has no Rust fixture"),
        }
    }

    /// Every row in `tests/golden/auth_status_text_oracle.jsonl`, captured by
    /// `tests/golden/auth_status_text_oracle_probe.ts` from the real legacy
    /// handler. Replaying the file (rather than restating the labels here)
    /// makes the golden the source of truth for order, labels and the
    /// `none`/label-less/`Not logged in` filtering rules.
    #[test]
    fn auth_status_text_replays_the_legacy_oracle() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        struct RestoreCwd(std::path::PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                std::env::set_current_dir(&self.0).expect("restore auth fixture cwd");
            }
        }
        let _cwd = RestoreCwd(env::current_dir().unwrap());
        let fixture = tempfile::tempdir().unwrap();
        env::set_current_dir(fixture.path()).unwrap();
        let cert_dir = PathBuf::from("target/auth-status-text-oracle");
        fs::create_dir_all(&cert_dir).unwrap();
        fs::write(cert_dir.join("client-cert.pem"), "cert").unwrap();
        fs::write(cert_dir.join("client-key.pem"), "key").unwrap();

        let rows: Vec<AuthTextOracleRow> = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/golden/auth_status_text_oracle.jsonl"
        ))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
        assert_eq!(rows.len(), 11, "the oracle must stay complete: {rows:?}");

        for row in &rows {
            // Each case starts from the clean set `scrub_env` established,
            // without inheriting the previous case's variables.
            for name in AUTH_TEST_ENV.iter().copied() {
                unsafe { env::remove_var(name) };
            }
            let (env_pairs, account) = auth_text_oracle_fixture(&row.case);
            for (name, value) in env_pairs {
                unsafe { env::set_var(name, value) };
            }
            let mut status = text_status("none", None, None);
            status.logged_in = !matches!(
                row.case.as_str(),
                "unauthenticated" | "proxy-without-credentials"
            );
            let lines =
                legacy_auth_status_lines(&status, account.as_ref(), LegacyApiProvider::from_env());
            assert_eq!(lines, row.expected_lines, "oracle case {}", row.case);
        }
        let _ = fs::remove_dir_all(&cert_dir);
    }

    /// The production account half: a stored Claude.ai subscriber becomes
    /// `Login method` plus organization/email, with no `Auth token` row, and a
    /// stored token without a tier still prints legacy's `Claude API` default.
    #[test]
    fn auth_status_text_derives_account_rows_from_the_stored_subscriber() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let mut status = text_status("stored_credentials", Some("Rust oauth.json"), None);
        status.subscription_type = Some("max".to_owned());
        let stored = stored_subscriber(Some("max"));
        let account = text_account_info(&status, Some(&stored));
        assert_eq!(account.subscription.as_deref(), Some("Claude Max"));
        assert_eq!(account.token_source, None);
        assert_eq!(account.organization.as_deref(), Some("Acme Org"));
        assert_eq!(account.email.as_deref(), Some("person@example.com"));
        assert_eq!(
            legacy_auth_status_lines(&status, Some(&account), LegacyApiProvider::FirstParty),
            vec![
                "Login method: Claude Max Account",
                "Organization: Acme Org",
                "Email: person@example.com",
            ]
        );

        // No stored tier: `getSubscriptionName()`'s default is "Claude API".
        status.subscription_type = None;
        let account = text_account_info(&status, Some(&stored_subscriber(None)));
        assert_eq!(account.subscription.as_deref(), Some("Claude API"));
    }

    /// An environment OAuth token wins the auth-method race, so the stale
    /// stored subscriber's organization/email stay hidden — legacy attaches
    /// them only to the claude.ai token source.
    #[test]
    fn auth_status_text_keeps_the_environment_token_ahead_of_a_stale_account() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let status = text_status("oauth_token", Some("CLAUDE_CODE_OAUTH_TOKEN"), None);
        let account = text_account_info(&status, Some(&stored_subscriber(Some("max"))));
        assert_eq!(
            account.token_source.as_deref(),
            Some("CLAUDE_CODE_OAUTH_TOKEN")
        );
        assert_eq!(account.subscription, None);
        assert_eq!(account.organization, None);
        assert_eq!(account.email, None);
    }

    /// `getAccountInformation()` is first-party only, so a stored account
    /// cannot leak account rows into a Bedrock/Vertex/Foundry table.
    #[test]
    fn auth_status_text_hides_account_rows_for_third_party_providers() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let account = TextAccountInfo {
            subscription: Some("Claude Max".to_owned()),
            organization: Some("Acme Org".to_owned()),
            email: Some("person@example.com".to_owned()),
            ..Default::default()
        };
        let status = text_status("none", None, None);
        let lines = legacy_auth_status_lines(&status, Some(&account), LegacyApiProvider::Bedrock);
        assert_eq!(lines[0], "API provider: AWS Bedrock");
        assert!(
            lines.iter().all(|line| !line.starts_with("Login method")
                && !line.starts_with("Organization")
                && !line.starts_with("Email")),
            "third-party account rows leaked: {lines:?}"
        );
    }

    /// `getProxyUrl()` preference order (`src/utils/proxy.ts:64-66`). The
    /// Windows environment is case-insensitive, so the oracle cannot hold two
    /// spellings at once; this pins the order from the legacy expression.
    #[test]
    fn auth_status_text_proxy_prefers_lowercase_variants_in_legacy_order() {
        let lookup = |pairs: &[(&str, &str)]| {
            let pairs: Vec<(String, String)> = pairs
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect();
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| key == name)
                    .map(|(_, value)| value.clone())
            }
        };
        assert_eq!(
            proxy_url_from(lookup(&[
                ("https_proxy", "http://lower-https"),
                ("HTTPS_PROXY", "http://upper-https"),
                ("http_proxy", "http://lower-http"),
                ("HTTP_PROXY", "http://upper-http"),
            ]))
            .as_deref(),
            Some("http://lower-https")
        );
        assert_eq!(
            proxy_url_from(lookup(&[
                ("HTTPS_PROXY", "http://upper-https"),
                ("http_proxy", "http://lower-http"),
            ]))
            .as_deref(),
            Some("http://upper-https")
        );
        assert_eq!(
            proxy_url_from(lookup(&[("http_proxy", "http://lower-http")])).as_deref(),
            Some("http://lower-http")
        );
        assert_eq!(
            proxy_url_from(lookup(&[("HTTP_PROXY", "http://upper-http")])).as_deref(),
            Some("http://upper-http")
        );
        assert_eq!(proxy_url_from(lookup(&[])), None);
    }

    /// `getMTLSConfig()` drops a certificate it cannot read (or an empty one),
    /// but the other half still produces its row.
    #[test]
    fn auth_status_text_mtls_rows_require_readable_nonempty_files() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("client-cert.pem");
        let key = dir.path().join("client-key.pem");
        fs::write(&cert, "").unwrap();
        fs::write(&key, "key-material").unwrap();
        unsafe {
            env::set_var("CLAUDE_CODE_CLIENT_CERT", &cert);
            env::set_var("CLAUDE_CODE_CLIENT_KEY", &key);
        }
        let mut status = text_status("none", None, None);
        status.logged_in = false;
        let lines = legacy_auth_status_lines(&status, None, LegacyApiProvider::FirstParty);
        assert!(
            lines
                .iter()
                .all(|line| !line.starts_with("mTLS client cert")),
            "an empty certificate file must not produce a row: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == &format!("mTLS client key: {}", key.display())),
            "the readable key must still produce its row: {lines:?}"
        );
    }

    /// Proxy/CA/mTLS rows are diagnostics, not credentials: the legacy
    /// handler sets `hasAuthProperty` from any printed row but computes
    /// `loggedIn` separately, so an unauthenticated session still ends with
    /// the `Not logged in` line after them.
    #[test]
    fn auth_status_text_keeps_not_logged_in_after_proxy_rows() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe { env::set_var("HTTPS_PROXY", "http://proxy.example.test:8080") };
        let mut status = text_status("none", None, None);
        status.logged_in = false;
        let lines = legacy_auth_status_lines(&status, None, LegacyApiProvider::FirstParty);
        assert_eq!(
            lines,
            vec![
                "Proxy: http://proxy.example.test:8080",
                "Not logged in. Run 'codeness auth login' to authenticate.",
            ]
        );
    }

    #[test]
    fn refresh_token_login_persists_rust_oauth_credentials() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.contains("refresh-old"));
            let body = r#"{"access_token":"access-secret","refresh_token":"refresh-new","expires_in":3600,"scope":"user:inference"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let old_url = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        let old_client = env::var_os("CLAUDE_CODE_OAUTH_CLIENT_ID");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("http://{address}/v1/oauth/token"),
            );
            env::set_var("CLAUDE_CODE_OAUTH_CLIENT_ID", "test-client");
        }
        with_config_dir(dir.path(), || {
            login_command(&["--refresh-token".into(), "refresh-old".into()]).unwrap();
        });
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_url);
        restore_env("CLAUDE_CODE_OAUTH_CLIENT_ID", old_client);
        server.join().unwrap();

        let stored = read_stored_oauth(dir.path()).unwrap();
        assert_eq!(stored.access_token, "access-secret");
        assert_ne!(stored.refresh_token.as_deref(), Some("refresh-old"));
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(status.logged_in);
        assert_eq!(status.auth_method, "stored_credentials");
    }

    #[test]
    fn manual_login_exchanges_authorization_code_with_pkce_fields() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.contains("\"grant_type\":\"authorization_code\""));
            assert!(request.contains("\"code\":\"code-1\""));
            assert!(request.contains("\"code_verifier\""));
            assert!(request.contains("\"state\""));
            let body =
                r#"{"access_token":"manual-access","expires_in":3600,"scope":"user:inference"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let old_url = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        let old_auth = env::var_os("CLAUDE_CODE_OAUTH_AUTHORIZE_URL");
        let old_redirect = env::var_os("CLAUDE_CODE_OAUTH_REDIRECT_URI");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("http://{address}/v1/oauth/token"),
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
                "https://authorize.example.test/oauth",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_REDIRECT_URI",
                "https://redirect.example.test/callback",
            );
        }
        with_config_dir(dir.path(), || {
            manual_login_with_mode(Some("code-1".into()), false).unwrap();
        });
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_url);
        restore_env("CLAUDE_CODE_OAUTH_AUTHORIZE_URL", old_auth);
        restore_env("CLAUDE_CODE_OAUTH_REDIRECT_URI", old_redirect);
        server.join().unwrap();
        assert_eq!(
            read_stored_oauth(dir.path()).unwrap().access_token,
            "manual-access"
        );
    }

    #[test]
    fn setup_token_requests_inference_only_and_does_not_persist_credentials() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            // Legacy asks for the long-lived setup token with the snake_case
            // `expires_in` field of the token POST
            // (`src/services/oauth/client.ts:126-127`, value from
            // `ConsoleOAuthFlow.tsx:361`). The `inferenceOnly` half of the flow
            // is NOT a token-body field — it selects the narrowed authorize-URL
            // scope (`client.ts:81-84`), which
            // `setup_token_authorize_url_narrows_scope_to_inference_only` pins.
            // The camelCase keys this test originally asserted appear nowhere in
            // `src/`; the test name still holds because the request is
            // inference-only (via the authorize URL) and still must not persist.
            assert!(request.contains("\"expires_in\":31536000"));
            assert!(request.contains("\"grant_type\":\"authorization_code\""));
            assert!(!request.contains("\"inferenceOnly\""));
            assert!(!request.contains("\"expiresIn\""));
            let body =
                r#"{"access_token":"setup-access","expires_in":3600,"scope":"user:inference"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let old_url = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        let old_auth = env::var_os("CLAUDE_CODE_OAUTH_AUTHORIZE_URL");
        let old_redirect = env::var_os("CLAUDE_CODE_OAUTH_REDIRECT_URI");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("http://{address}/v1/oauth/token"),
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
                "https://authorize.example.test/oauth",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_REDIRECT_URI",
                "https://redirect.example.test/callback",
            );
        }
        with_config_dir(dir.path(), || {
            manual_login_with_mode(Some("setup-code".into()), true).unwrap();
        });
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_url);
        restore_env("CLAUDE_CODE_OAUTH_AUTHORIZE_URL", old_auth);
        restore_env("CLAUDE_CODE_OAUTH_REDIRECT_URI", old_redirect);
        server.join().unwrap();
        assert!(!dir.path().join("oauth.json").exists());
    }

    #[test]
    fn oauth_callback_listener_validates_state_and_code() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            stream
                .write_all(
                    b"GET /callback?code=code-7&state=state-7 HTTP/1.1\r\nHost: localhost\r\n\r\n",
                )
                .unwrap();
        });
        assert_eq!(
            receive_oauth_callback(&listener, "state-7").unwrap(),
            "code-7"
        );
        client.join().unwrap();
    }

    #[test]
    fn authorize_url_matches_legacy_build_auth_url_parameter_set() {
        // Legacy `buildAuthUrl` (`src/services/oauth/client.ts:46-105`) is the
        // spec: these eight parameters, `code_challenge_method=S256`, and the
        // redirect the flow will listen on. Asserted against the decoded query
        // so percent-encoding of the scope spaces cannot hide a rename.
        let url = build_authorize_url(
            "https://claude.com/cai/oauth/authorize",
            "test-client",
            "http://localhost:4312/callback",
            "user:profile user:inference",
            "challenge-1",
            "state-1",
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.path(), "/cai/oauth/authorize");
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        let find = |want: &str| {
            pairs
                .iter()
                .find(|(name, _)| name == want)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(find("code").as_deref(), Some("true"));
        assert_eq!(find("client_id").as_deref(), Some("test-client"));
        assert_eq!(find("response_type").as_deref(), Some("code"));
        assert_eq!(
            find("redirect_uri").as_deref(),
            Some("http://localhost:4312/callback")
        );
        assert_eq!(
            find("scope").as_deref(),
            Some("user:profile user:inference")
        );
        assert_eq!(find("code_challenge").as_deref(), Some("challenge-1"));
        assert_eq!(find("code_challenge_method").as_deref(), Some("S256"));
        assert_eq!(find("state").as_deref(), Some("state-1"));
        assert_eq!(pairs.len(), 8, "exactly legacy's parameters: {pairs:?}");
    }

    #[test]
    fn setup_token_authorize_url_narrows_scope_to_inference_only() {
        // `inferenceOnly` reaches the server *only* through this scope narrowing
        // (`src/services/oauth/client.ts:81-84`); a normal login sends the full
        // union. This is where the token-class request actually lives, so the
        // claim in the setup-token test's name is verified here.
        let _guard = env_guard();
        // configured_scopes(false) below reads CLAUDE_CODE_OAUTH_SCOPES.
        let _scrub = scrub_env();
        let narrowed = configured_scopes(true);
        assert_eq!(
            narrowed, "user:inference",
            "setup-token must request the inference scope alone"
        );
        let full = configured_scopes(false);
        for scope in ALL_OAUTH_SCOPES {
            assert!(
                full.split(' ').any(|granted| granted == scope),
                "normal login lost scope {scope}: {full}"
            );
        }
        assert!(
            full.contains("org:create_api_key"),
            "the Console scope is part of legacy's union: {full}"
        );
    }

    #[test]
    fn default_scope_union_equals_legacy_all_oauth_scopes() {
        // Pinned against `ALL_OAUTH_SCOPES` (`src/constants/oauth.ts:56-58`),
        // which the probe confirmed is the 6-element deduplicated union.
        let _guard = env_guard();
        // The scrub restores the host value on drop; previously this test
        // removed the variable without snapshotting it, leaking the deletion
        // into every later test in the process.
        let _scrub = scrub_env();
        unsafe { env::remove_var("CLAUDE_CODE_OAUTH_SCOPES") };
        assert_eq!(
            configured_scopes(false),
            "org:create_api_key user:profile user:inference user:sessions:claude_code \
             user:mcp_servers user:file_upload"
        );
    }

    #[test]
    fn oauth_beta_header_and_client_metadata_url_match_the_legacy_constants() {
        // `OAUTH_BETA_HEADER` (`src/constants/oauth.ts:36`) is sent as
        // `anthropic-beta` by the API-key profile fetcher; the value is the
        // contract, not merely a constant the compiler happened to keep.
        assert_eq!(OAUTH_BETA_HEADER, "oauth-2025-04-20");
        // `MCP_CLIENT_METADATA_URL` (`src/constants/oauth.ts:113-114`): the
        // client-id-metadata document the MCP authorization flow registers.
        assert_eq!(
            crate::mcp::MCP_CLIENT_METADATA_URL,
            "https://claude.ai/oauth/claude-code-client-metadata"
        );
    }

    #[test]
    fn capture_selection_prefers_explicit_code_then_manual_then_browser() {
        // The browser flow is the *default*, which is what makes `codeness auth
        // login` with no arguments legacy's `/login` equivalent rather than a
        // refusal. An explicit code never opens a browser; `--manual` is the
        // only way to ask for the paste prompt.
        assert_eq!(
            code_capture_for(Some("code-1"), false),
            CodeCapture::Supplied
        );
        assert_eq!(
            code_capture_for(Some("code-1"), true),
            CodeCapture::Supplied,
            "a supplied code outranks --manual: there is nothing to paste"
        );
        assert_eq!(
            code_capture_for(None, true),
            CodeCapture::ManualPaste,
            "--manual means the copy-paste page"
        );
        assert_eq!(
            code_capture_for(None, false),
            CodeCapture::Automatic,
            "plain `auth login` is the browser/loopback flow, not an error"
        );
    }

    #[test]
    fn manual_paste_code_requires_code_and_matching_state() {
        // Legacy splits `code#state` and rejects a missing half
        // (`src/components/ConsoleOAuthFlow.tsx:315-324`), then compares state
        // against the generated one. Both halves are CSRF defenses, so neither
        // may be relaxed for convenience.
        assert_eq!(
            parse_manual_oauth_code("abc-123#state-9", "state-9").unwrap(),
            "abc-123"
        );
        assert!(parse_manual_oauth_code("abc-123", "state-9").is_err());
        assert!(parse_manual_oauth_code("abc-123#", "state-9").is_err());
        assert!(parse_manual_oauth_code("#state-9", "state-9").is_err());
        assert!(parse_manual_oauth_code("abc-123#other", "state-9").is_err());
        // Legacy splits with `value.split('#')` and destructures two
        // (`ConsoleOAuthFlow.tsx:316`), so for `ab#cd#state-9` the state half is
        // `cd`, not `state-9` -- the trailing `#state-9` is discarded by the
        // destructure, and `cd` does not match the generated state. Legacy
        // therefore rejects this input, and so does `split_once` here: the first
        // separator makes the state `cd#state-9`, which mismatches. An earlier
        // version of this test asserted `Ok("ab")` and contradicted both its own
        // comment and legacy.
        assert!(parse_manual_oauth_code("ab#cd#state-9", "state-9").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn legacy_claudex_envelope_files_still_decrypt() {
        // Daily-driver builds before the codeness rename wrote
        // `claudexCredential` envelopes with legacy DPAPI entropy. An
        // upgraded binary must keep reading those files (accepting the
        // legacy field and entropy) instead of stranding the user signed
        // out — writes still emit only the current envelope.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credentials.json");
        let plaintext = br#"{"claudeAiOauth":{"accessToken":"legacy-secret"}}"#;
        let encrypted = super::dpapi::protect_with(
            plaintext,
            super::LEGACY_DPAPI_CREDENTIAL_ENTROPY,
        )
        .unwrap();
        let document = serde_json::json!({
            super::LEGACY_CREDENTIAL_ENVELOPE_FIELD: {
                "version": super::CREDENTIAL_ENVELOPE_VERSION,
                "protection": super::DPAPI_CURRENT_USER_PROTECTION,
                "payload": URL_SAFE_NO_PAD.encode(encrypted),
            }
        });
        fs::write(&path, document.to_string()).unwrap();
        assert_eq!(
            read_private_credential_file(
                &path,
                MAX_STORED_OAUTH_BYTES,
                "credentials",
                "run `codeness auth login` to replace the file",
            )
            .unwrap(),
            plaintext
        );
    }

    #[test]
    fn credential_write_is_atomic_and_leaves_no_plaintext_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        let warning =
            write_oauth_credentials(&path, br#"{"access_token":"written-secret"}"#).unwrap();
        // The warning is the ACL outcome: either the Windows DACL was
        // tightened (no warning) or `icacls` could not run.
        let _ = warning;
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("written-secret"), "{on_disk}");
        assert!(on_disk.contains(CREDENTIAL_ENVELOPE_FIELD), "{on_disk}");
        assert_eq!(
            read_private_credential_file(
                &path,
                MAX_STORED_OAUTH_BYTES,
                "OAuth credentials",
                "run `codeness auth login` to replace the file",
            )
            .unwrap(),
            br#"{"access_token":"written-secret"}"#
        );
        // The previous implementation wrote a predictable `oauth.json.tmp` and
        // left it behind on a failed rename; a NamedTempFile cannot do that.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "oauth.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary credential file left behind: {leftovers:?}"
        );
        assert!(!dir.path().join("oauth.json.tmp").exists());
    }

    #[test]
    fn credential_write_replaces_existing_file_without_deleting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        write_oauth_credentials(&path, br#"{"access_token":"first"}"#).unwrap();
        write_oauth_credentials(&path, br#"{"access_token":"second"}"#).unwrap();
        let plaintext = read_private_credential_file(
            &path,
            MAX_STORED_OAUTH_BYTES,
            "OAuth credentials",
            "run `codeness auth login` to replace the file",
        )
        .unwrap();
        assert_eq!(plaintext, br#"{"access_token":"second"}"#);
    }

    #[test]
    fn credential_write_tightens_the_windows_acl_or_warns() {
        // Either the DACL is actually tightened (no warning, and `icacls`
        // shows no read-execute ace), or the reduced-ACL warning is returned.
        // The payload itself is DPAPI-encrypted either way.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        let warning = write_oauth_credentials(&path, b"{}").unwrap();
        match warning {
            Some(warning) => assert!(
                warning.contains("DPAPI"),
                "warning should name the exposure: {warning}"
            ),
            None => {
                let output = std::process::Command::new("icacls")
                    .arg(&path)
                    .output()
                    .expect("icacls runs");
                assert!(output.status.success());
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(
                    !text.contains("(RX)") && !text.contains("(R)"),
                    "tightened DACL must carry no read ace: {text}"
                );
            }
        }
    }

    #[test]
    fn protected_credential_envelope_roundtrips_and_migrates_legacy_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        let legacy = br#"{"access_token":"legacy-token","refresh_token":"legacy-refresh"}"#;
        fs::write(&path, legacy).unwrap();
        assert_eq!(
            read_private_credential_file(
                &path,
                MAX_STORED_OAUTH_BYTES,
                "OAuth credentials",
                "run `codeness auth login` to replace the file",
            )
            .unwrap(),
            legacy,
            "a legacy plaintext record remains readable for migration"
        );

        write_private_credential_file(&path, legacy).unwrap();
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("legacy-token"), "{on_disk}");
        assert!(!on_disk.contains("legacy-refresh"), "{on_disk}");
        let envelope: serde_json::Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(
            envelope[CREDENTIAL_ENVELOPE_FIELD]["version"],
            CREDENTIAL_ENVELOPE_VERSION
        );
        assert_eq!(
            envelope[CREDENTIAL_ENVELOPE_FIELD]["protection"],
            DPAPI_CURRENT_USER_PROTECTION
        );
        assert_eq!(
            read_private_credential_file(
                &path,
                MAX_STORED_OAUTH_BYTES,
                "OAuth credentials",
                "run `codeness auth login` to replace the file",
            )
            .unwrap(),
            legacy
        );
    }

    #[test]
    fn protected_credential_envelope_rejects_corruption_and_unsupported_schemes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth.json");
        write_private_credential_file(&path, br#"{"access_token":"protected-token"}"#).unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        let mut tampered = original.clone();
        tampered[CREDENTIAL_ENVELOPE_FIELD]["payload"] =
            serde_json::Value::String("AAAA".to_owned());
        fs::write(&path, serde_json::to_vec(&tampered).unwrap()).unwrap();
        let error = read_private_credential_file(
            &path,
            MAX_STORED_OAUTH_BYTES,
            "OAuth credentials",
            "run `codeness auth login` to replace the file",
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("could not decrypt protected OAuth credentials"),
            "{error:#}"
        );

        let mut unsupported_protection = original.clone();
        unsupported_protection[CREDENTIAL_ENVELOPE_FIELD]["protection"] =
            serde_json::Value::String("plaintext".to_owned());
        fs::write(&path, serde_json::to_vec(&unsupported_protection).unwrap()).unwrap();
        let error = read_private_credential_file(
            &path,
            MAX_STORED_OAUTH_BYTES,
            "OAuth credentials",
            "run `codeness auth login` to replace the file",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported credential protection"),
            "{error}"
        );

        let mut unsupported_version = original;
        unsupported_version[CREDENTIAL_ENVELOPE_FIELD]["version"] =
            serde_json::Value::from(CREDENTIAL_ENVELOPE_VERSION + 1);
        fs::write(&path, serde_json::to_vec(&unsupported_version).unwrap()).unwrap();
        let error = read_private_credential_file(
            &path,
            MAX_STORED_OAUTH_BYTES,
            "OAuth credentials",
            "run `codeness auth login` to replace the file",
        )
        .unwrap_err();
        assert!(error.to_string().contains("version 2"), "{error}");
    }

    #[test]
    fn stored_oauth_debug_redacts_both_tokens() {
        let stored = StoredOAuth {
            access_token: "access-debug-secret".to_owned(),
            refresh_token: Some("refresh-debug-secret".to_owned()),
            expires_at: None,
            scopes: vec!["user:inference".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        let debug = format!("{stored:?}");
        assert!(!debug.contains("access-debug-secret"), "{debug}");
        assert!(!debug.contains("refresh-debug-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn subscriber_flags_follow_legacy_scope_and_tier_rules() {
        use serde_json::json;
        // Inference scope = Claude.ai subscriber (legacy `isClaudeAISubscriber`).
        assert_eq!(
            subscriber_flags_for(Some(&json!({"scopes": ["user:inference"]})), false, false),
            (true, false)
        );
        // Enterprise tier elevates the enterprise leg.
        assert_eq!(
            subscriber_flags_for(
                Some(&json!({"scopes": ["user:inference"], "subscriptionType": "enterprise"})),
                false,
                false
            ),
            (true, true)
        );
        // Account-wrapped shape and snake_case field are accepted.
        assert_eq!(
            subscriber_flags_for(
                Some(
                    &json!({"account": {"scopes": ["user:inference"], "subscription_type": "enterprise"}})
                ),
                false,
                false
            ),
            (true, true)
        );
        // No inference scope: not a subscriber, whatever the tier says.
        assert_eq!(
            subscriber_flags_for(
                Some(&json!({"scopes": ["user:profile"], "subscriptionType": "enterprise"})),
                false,
                false
            ),
            (false, false)
        );
        // 3P and external-token legs disable Anthropic auth outright.
        assert_eq!(
            subscriber_flags_for(
                Some(&json!({"scopes": ["user:inference"], "subscriptionType": "enterprise"})),
                true,
                false
            ),
            (false, false)
        );
        assert_eq!(
            subscriber_flags_for(Some(&json!({"scopes": ["user:inference"]})), false, true),
            (false, false)
        );
        // Missing/corrupt record is the API-key answer.
        assert_eq!(subscriber_flags_for(None, false, false), (false, false));
        assert_eq!(
            subscriber_flags_for(Some(&json!({})), false, false),
            (false, false)
        );
    }

    #[test]
    fn stored_access_token_reads_the_stored_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("oauth.json"),
            r#"{"access_token":"tok-123","scopes":["user:inference"]}"#,
        )
        .unwrap();
        assert_eq!(stored_access_token(dir.path()).as_deref(), Some("tok-123"));
        std::fs::write(dir.path().join("oauth.json"), "{}").unwrap();
        assert_eq!(stored_access_token(dir.path()), None);
        std::fs::remove_file(dir.path().join("oauth.json")).unwrap();
        assert_eq!(stored_access_token(dir.path()), None);
    }

    #[test]
    fn stored_oauth_round_trips_subscription_fields_when_present() {
        // Records written by tooling that DOES know the tier must survive a
        // deserialize/serialize round trip; Rust-native writes omit the
        // fields entirely (skip_serializing_if).
        // The camelCase aliases accept a legacy-shaped record...
        let stored: StoredOAuth = serde_json::from_str(
            r#"{"access_token":"t","scopes":[],"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}"#,
        )
        .unwrap();
        assert_eq!(stored.subscription_type.as_deref(), Some("max"));
        assert_eq!(
            stored.rate_limit_tier.as_deref(),
            Some("default_claude_max_20x")
        );
        // ...while Rust writes its own snake_case shape.
        let written = serde_json::to_string(&stored).unwrap();
        assert!(written.contains("\"subscription_type\":\"max\""));
        let native = StoredOAuth {
            access_token: "t".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: Vec::new(),
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        let written = serde_json::to_string(&native).unwrap();
        assert!(!written.contains("subscriptionType"));
    }

    #[test]
    fn stored_oauth_round_trips_the_account_envelope() {
        let stored: StoredOAuth = serde_json::from_str(
            r#"{"access_token":"t","scopes":[],"account":{"accountUuid":"acc-1","emailAddress":"user@example.test","organizationUuid":"org-1","displayName":"Test User","billingType":"stripe_subscription"}}"#,
        )
        .unwrap();
        let account = stored.account.as_ref().expect("account envelope");
        assert_eq!(account.account_uuid, "acc-1");
        assert_eq!(account.email_address, "user@example.test");
        assert_eq!(account.organization_uuid.as_deref(), Some("org-1"));
        let written = serde_json::to_string(&stored).unwrap();
        assert!(
            written.contains(r#""account":{"accountUuid":"acc-1""#),
            "{written}"
        );
        let native = StoredOAuth {
            access_token: "t".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: Vec::new(),
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        let written = serde_json::to_string(&native).unwrap();
        assert!(!written.contains("\"account\""), "{written}");
    }

    #[test]
    fn profile_derived_maps_the_org_type_switch_and_envelope() {
        let profile = serde_json::json!({
            "account": {"uuid":"acc-9","email":"user@example.test","display_name":"Test User","created_at":"2024-01-01T00:00:00Z"},
            "organization": {"uuid":"org-9","organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x","has_extra_usage_enabled":true,"billing_type":"stripe_subscription","subscription_created_at":"2024-02-01T00:00:00Z"}
        });
        let derived = profile_derived_from_raw(&profile).expect("well-formed profile");
        assert_eq!(derived.subscription_type.as_deref(), Some("max"));
        assert_eq!(derived.account.account_uuid, "acc-9");
        assert_eq!(
            derived.account.billing_type.as_deref(),
            Some("stripe_subscription")
        );
        for (org_type, expected) in [
            ("claude_pro", Some("pro")),
            ("claude_enterprise", Some("enterprise")),
            ("claude_team", Some("team")),
            ("claude_console", None),
        ] {
            let mut profile = profile.clone();
            profile["organization"]["organization_type"] =
                serde_json::Value::String(org_type.to_owned());
            assert_eq!(
                profile_derived_from_raw(&profile)
                    .unwrap()
                    .subscription_type
                    .as_deref(),
                expected,
                "org_type {org_type}"
            );
        }
        let mut broken = profile.clone();
        broken["account"]["uuid"] = serde_json::Value::Null;
        assert!(profile_derived_from_raw(&broken).is_none());
    }

    #[test]
    fn oauth_account_gates_follow_legacy_scope_and_profile_rules() {
        assert_eq!(
            parse_scopes(Some("user:profile user:inference")),
            vec!["user:profile", "user:inference"]
        );
        assert_eq!(parse_scopes(None), Vec::<String>::new());
        assert!(has_profile_scope(&["user:profile".into()]));
        assert!(!has_profile_scope(&["user:inference".into()]));
        let complete = StoredOAuth {
            access_token: "t".into(),
            refresh_token: None,
            expires_at: None,
            scopes: vec!["user:profile".into(), "user:inference".into()],
            subscription_type: Some("max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            account: Some(OauthAccountInfo {
                account_uuid: "acc-1".into(),
                email_address: "e@example.test".into(),
                billing_type: Some("stripe_subscription".into()),
                account_created_at: Some("2024-01-01".into()),
                subscription_created_at: Some("2024-02-01".into()),
                ..OauthAccountInfo::default()
            }),
        };
        assert!(profile_already_complete(&complete));
        let incomplete = StoredOAuth {
            account: None,
            subscription_type: None,
            ..complete.clone()
        };
        assert!(!profile_already_complete(&incomplete));
        assert!(!account_info_needs_populating(&complete, true));
        assert!(account_info_needs_populating(&incomplete, true));
        assert!(!account_info_needs_populating(&incomplete, false));
        let fallback = token_account_envelope(Some("acc-2"), Some("e@example.test"), Some("org-2"))
            .expect("identity");
        assert_eq!(fallback.account_uuid, "acc-2");
        assert!(fallback.billing_type.is_none());
    }

    #[test]
    fn account_info_wire_calls_are_loopback_testable_without_token_values() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let api_base = format!("http://{address}");
        let server = std::thread::spawn(move || {
            let mut seen: Vec<String> = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 8192];
                let size = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..size]).to_string();
                seen.push(request.clone());
                let body = if request.contains("GET /api/oauth/profile") {
                    r#"{"account":{"uuid":"acc-9","email":"user@example.test","display_name":"Test User","created_at":"2024-01-01T00:00:00Z"},"organization":{"uuid":"org-9","organization_type":"claude_pro","rate_limit_tier":"default","has_extra_usage_enabled":false,"billing_type":"stripe_subscription","subscription_created_at":"2024-02-01T00:00:00Z"}}"#
                } else if request.contains("GET /api/oauth/claude_cli/roles") {
                    r#"{"organization_role":"owner","workspace_role":"editor","organization_name":"Test Org"}"#
                } else if request.contains("POST /api/oauth/claude_cli/create_api_key") {
                    r#"{"raw_key":"sk-created-key"}"#
                } else {
                    r#"{}"#
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            }
            seen
        });
        let profile =
            fetch_profile_from_token_with_base("bearer-shaped", &api_base).expect("profile fetch");
        let derived = profile_derived_from_raw(&profile).expect("profile maps");
        assert_eq!(derived.subscription_type.as_deref(), Some("pro"));
        let mut stored = StoredOAuth {
            access_token: "bearer-shaped".into(),
            refresh_token: None,
            expires_at: None,
            scopes: vec!["user:profile".into()],
            subscription_type: None,
            rate_limit_tier: None,
            account: Some(derived.account.clone()),
        };
        fetch_and_store_user_roles_with_base(&mut stored, &api_base).unwrap();
        assert_eq!(
            stored
                .account
                .as_ref()
                .unwrap()
                .organization_role
                .as_deref(),
            Some("owner")
        );
        let key = create_api_key_with_base("bearer-shaped", &api_base).unwrap();
        assert_eq!(key, "sk-created-key");
        let seen = server.join().unwrap();
        for request in &seen {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer "),
                "Bearer header: {request:?}"
            );
        }
    }

    /// One request/response pair for the OAuth account-info fixture:
    /// a substring the request must contain, the status line, and the body.
    type FixtureStep = (&'static str, &'static str, &'static str);

    /// A loopback server that answers the account-info wire calls in order.
    /// Returns its base URL and a handle yielding every request line it saw.
    fn spawn_account_fixture(
        steps: Vec<FixtureStep>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (request_contains, status, body) in steps {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 8192];
                let size = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..size]).to_string();
                assert!(
                    request.contains(request_contains),
                    "expected {request_contains:?} in {request:?}"
                );
                seen.push(request);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (base, handle)
    }

    fn console_profile() -> &'static str {
        r#"{"account":{"uuid":"acc-console","email":"console@example.test","created_at":"2024-01-01T00:00:00Z"},"organization":{"uuid":"org-console","organization_type":"claude_console","billing_type":"stripe_subscription","subscription_created_at":"2024-02-01T00:00:00Z"}}"#
    }

    const CONSOLE_TOKEN: &str = r#"{"access_token":"console-access","refresh_token":"console-refresh","expires_in":3600,"scope":"org:create_api_key user:profile"}"#;
    const ROLES: &str = r#"{"organization_role":"owner","workspace_role":"editor","organization_name":"Console Org"}"#;
    const CREATED_KEY: &str = r#"{"raw_key":"sk-ant-api03-created-key"}"#;

    fn isolated_oauth_env(root: &Path) -> (PathBuf, PathBuf) {
        let legacy = root.join("legacy");
        let codeness = root.join("codeness");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&codeness).unwrap();
        // SAFETY: both mutations happen under `env_guard()` and `scrub_env()`
        // restores the host values on drop.
        unsafe {
            env::set_var("CLAUDE_CONFIG_DIR", &legacy);
            env::set_var("CODENESS_CONFIG_DIR", &codeness);
        }
        (legacy, codeness)
    }

    #[test]
    fn console_login_persists_and_reads_back_the_minted_api_key() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        let (base, server) = spawn_account_fixture(vec![
            ("POST /v1/oauth/token", "200 OK", CONSOLE_TOKEN),
            ("GET /api/oauth/profile", "200 OK", console_profile()),
            ("GET /api/oauth/claude_cli/roles", "200 OK", ROLES),
            (
                "POST /api/oauth/claude_cli/create_api_key",
                "200 OK",
                CREATED_KEY,
            ),
        ]);
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{base}/v1/oauth/token"),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &base);
        }

        manual_login_capture(Some("code-1".to_owned()), false, false)
            .expect("Console login succeeds");

        assert_eq!(server.join().unwrap().len(), 4);
        let paths = crate::config::SettingsPaths::resolve().unwrap();
        let global = read_json_file(&paths.legacy_global_config_file())
            .expect("global config written by the Console login");
        assert_eq!(
            global
                .get("primaryApiKey")
                .and_then(serde_json::Value::as_str),
            Some("sk-ant-api03-created-key")
        );
        let normalized = normalize_api_key_for_config("sk-ant-api03-created-key");
        let approved = global
            .pointer("/customApiKeyResponses/approved")
            .and_then(serde_json::Value::as_array)
            .expect("approved key list");
        assert!(
            approved
                .iter()
                .any(|value| value.as_str() == Some(normalized.as_str())),
            "approved list must carry the normalized key: {approved:?}"
        );

        // The actual provider reader must find the persisted key.
        let resolved = anthropic_api_key_with_source(false, false, &paths).unwrap();
        assert_eq!(resolved.key.as_deref(), Some("sk-ant-api03-created-key"));
        assert_eq!(resolved.source, "/login managed key");

        let stored = read_stored_oauth(&paths.codeness_home).unwrap();
        assert_eq!(stored.access_token, "console-access");
        assert_eq!(
            stored.account.unwrap().organization_uuid.as_deref(),
            Some("org-console")
        );
    }

    #[test]
    fn console_login_fails_when_the_minted_api_key_cannot_be_persisted() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (legacy, codeness) = isolated_oauth_env(root.path());
        // `saveApiKey`'s config write targets `<legacy>/.claude.json`. A
        // directory at that path makes the atomic replace fail on every
        // platform, which is the "credential store unavailable" case.
        fs::create_dir_all(legacy.join(".claude.json")).unwrap();
        let (base, server) = spawn_account_fixture(vec![
            ("POST /v1/oauth/token", "200 OK", CONSOLE_TOKEN),
            ("GET /api/oauth/profile", "200 OK", console_profile()),
            ("GET /api/oauth/claude_cli/roles", "200 OK", ROLES),
            (
                "POST /api/oauth/claude_cli/create_api_key",
                "200 OK",
                CREATED_KEY,
            ),
        ]);
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{base}/v1/oauth/token"),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &base);
        }

        let error = manual_login_capture(Some("code-1".to_owned()), false, false)
            .expect_err("a failed API-key write must fail the login");
        assert!(
            format!("{error:#}").contains("could not persist the API key"),
            "write failure must name persistence, got: {error:#}"
        );
        server.join().unwrap();
        assert!(
            !codeness.join("oauth.json").exists(),
            "a failed login must not persist the OAuth record"
        );
    }

    #[test]
    fn console_login_propagates_the_mint_error_like_legacy() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (legacy, codeness) = isolated_oauth_env(root.path());
        let (base, server) = spawn_account_fixture(vec![
            ("POST /v1/oauth/token", "200 OK", CONSOLE_TOKEN),
            ("GET /api/oauth/profile", "200 OK", console_profile()),
            ("GET /api/oauth/claude_cli/roles", "200 OK", ROLES),
            (
                "POST /api/oauth/claude_cli/create_api_key",
                "500 Internal Server Error",
                r#"{"error":"mint failed"}"#,
            ),
        ]);
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{base}/v1/oauth/token"),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &base);
        }

        let error = manual_login_capture(Some("code-1".to_owned()), false, false)
            .expect_err("legacy lets the createAndStoreApiKey throw escape login");
        assert!(
            format!("{error:#}").contains("Failed to create API key (HTTP 500)"),
            "mint error must propagate, got: {error:#}"
        );
        server.join().unwrap();
        assert!(!legacy.join(".claude.json").exists());
        assert!(!codeness.join("oauth.json").exists());
    }

    #[test]
    fn startup_populate_persists_the_account_envelope() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, codeness) = isolated_oauth_env(root.path());
        let stored = StoredOAuth {
            access_token: "startup-access".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: vec!["user:profile".to_owned(), "user:inference".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        fs::write(
            codeness.join("oauth.json"),
            serde_json::to_vec(&stored).unwrap(),
        )
        .unwrap();
        let profile = r#"{"account":{"uuid":"acc-startup","email":"startup@example.test","created_at":"2024-01-01T00:00:00Z"},"organization":{"uuid":"org-startup","organization_type":"claude_max","rate_limit_tier":"default","has_extra_usage_enabled":true,"billing_type":"stripe_subscription","subscription_created_at":"2024-02-01T00:00:00Z"}}"#;
        let (base, server) =
            spawn_account_fixture(vec![("GET /api/oauth/profile", "200 OK", profile)]);
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &base) };

        assert!(
            populate_account_info_at_startup(),
            "an incomplete subscriber record must be populated"
        );
        server.join().unwrap();
        let updated = read_stored_oauth(&codeness).unwrap();
        assert_eq!(updated.subscription_type.as_deref(), Some("max"));
        assert_eq!(updated.rate_limit_tier.as_deref(), Some("default"));
        let account = updated.account.expect("account envelope persisted");
        assert_eq!(account.account_uuid, "acc-startup");
        assert_eq!(account.email_address, "startup@example.test");
        assert_eq!(account.organization_uuid.as_deref(), Some("org-startup"));
        assert_eq!(account.billing_type.as_deref(), Some("stripe_subscription"));
        assert_eq!(
            account.account_created_at.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );

        // A complete record is a no-op; a second call dials nothing.
        assert!(!populate_account_info_at_startup());
    }

    #[test]
    fn startup_populate_stores_the_env_account_without_a_subscriber_fetch() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, codeness) = isolated_oauth_env(root.path());
        let stored = StoredOAuth {
            access_token: "env-access".to_owned(),
            refresh_token: None,
            expires_at: None,
            // No `user:inference`: the subscriber gate must stop after the
            // env-var account is stored, exactly as `isClaudeAISubscriber()`
            // does in `client.ts:488-498`.
            scopes: vec!["org:create_api_key".to_owned(), "user:profile".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        fs::write(
            codeness.join("oauth.json"),
            serde_json::to_vec(&stored).unwrap(),
        )
        .unwrap();
        unsafe {
            env::set_var("CLAUDE_CODE_ACCOUNT_UUID", "acc-env");
            env::set_var("CLAUDE_CODE_USER_EMAIL", "env@example.test");
            env::set_var("CLAUDE_CODE_ORGANIZATION_UUID", "org-env");
        }

        assert!(populate_account_info_at_startup());
        let updated = read_stored_oauth(&codeness).unwrap();
        let account = updated.account.expect("env account persisted");
        assert_eq!(account.account_uuid, "acc-env");
        assert_eq!(account.email_address, "env@example.test");
        assert_eq!(account.organization_uuid.as_deref(), Some("org-env"));
        assert!(
            updated.subscription_type.is_none(),
            "no profile fetch may run for a non-subscriber"
        );
    }

    #[test]
    fn startup_populate_is_fail_open_when_the_profile_fetch_fails() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, codeness) = isolated_oauth_env(root.path());
        let stored = StoredOAuth {
            access_token: "failing-access".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: vec!["user:profile".to_owned(), "user:inference".to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        let before = serde_json::to_vec(&stored).unwrap();
        fs::write(codeness.join("oauth.json"), &before).unwrap();
        let (base, server) = spawn_account_fixture(vec![(
            "GET /api/oauth/profile",
            "500 Internal Server Error",
            "{}",
        )]);
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &base) };

        assert!(
            !populate_account_info_at_startup(),
            "a failed profile fetch changes nothing and must not panic"
        );
        server.join().unwrap();
        assert_eq!(
            fs::read(codeness.join("oauth.json")).unwrap(),
            before,
            "a failed populate must leave the credential record untouched"
        );
    }

    #[test]
    fn oauth_endpoint_rejects_credential_bearing_urls() {
        // Kept as an explicit guard: `validate_oauth_endpoint` is the only thing
        // standing between `CLAUDE_CODE_OAUTH_TOKEN_URL` and sending a bearer
        // token to a host the operator did not intend.
        assert!(validate_oauth_endpoint("https://user:pw@example.test/token").is_err());
        assert!(validate_oauth_endpoint("https://example.test:8443/token").is_ok());
    }

    #[test]
    fn authorize_destination_policy_is_narrower_than_the_token_policy_on_purpose() {
        // The asymmetry this lane was asked to settle, pinned so the next reader
        // cannot "fix" it by unifying the two. The authorize leg stays narrower
        // than the token leg in the dimension that matters to IT: the token guard
        // forbids a query and a fragment, while an authorize URL legitimately
        // carries query parameters — that is exactly what `build_authorize_url`
        // appends. Scheme policy is now SHARED between the legs (https, plus HTTP
        // for a loopback hostname), so narrowness no longer rests on scheme.
        //
        // Cleartext to a non-loopback host is refused on BOTH legs. The citation
        // that used to justify the wide arm here — `src/constants/oauth.ts:160-161`
        // — was read for this change and does not support it: it builds
        // CLAUDE_AI_AUTHORIZE_URL from `http://localhost:4000` and
        // CONSOLE_AUTHORIZE_URL from `http://localhost:3000`, both loopback by
        // hostname, and no other non-loopback `http://` OAuth URL exists in `src/`
        // (measured: grep for `http://` in src/constants/oauth.ts returns only the
        // four localhost lines). The one configuration that would have wanted a
        // LAN-HTTP authorize page could never have completed a login either,
        // because the token leg already refused that shape — pinned two asserts
        // below, green at this repo's base, so the wide arm bought an unusable
        // half-flow at the cost of cleartext.
        assert!(
            validate_oauth_authorize_destination("http://idp.internal.test:8080/oauth/authorize")
                .is_err(),
            "cleartext to a non-loopback host must be refused on the authorize leg too"
        );
        // The loopback carve-out, which is what the oauth.ts:160-161 cite DOES
        // support, and which legacy's own dev layout needs.
        assert!(
            validate_oauth_authorize_destination("http://localhost:4000/oauth/authorize").is_ok(),
            "legacy's own local authorize origin must be accepted"
        );
        // Same shape, refused on both legs now — the authorize half joins the
        // token half, whose refusal here is what made the wide arm useless.
        assert!(validate_oauth_endpoint("http://idp.internal.test:8080/token").is_err());
        // A query on the authorize leg is kept, not rejected — `query_pairs_mut`
        // appends, so `?prompt=login` is a parameter the IdP asked for.
        let kept =
            validate_oauth_authorize_destination("https://idp.example.test/oauth?prompt=login")
                .expect("operator query must be accepted");
        assert_eq!(kept.query(), Some("prompt=login"));
        // And the token leg still refuses one, which is the other half of the split.
        assert!(validate_oauth_endpoint("https://idp.example.test/token?prompt=login").is_err());
    }

    #[test]
    fn custom_oauth_base_accepts_only_the_three_approved_bases() {
        // Legacy's list, `src/constants/oauth.ts:179-183`, and its gate, `:202-207`.
        // Pinned as a positive set first: an allowlist whose tests only check
        // refusals can go red-safe by rejecting everything, which for a FedStart
        // operator means their own login stops working.
        let _guard = env_guard();
        let _scrub = scrub_env();
        assert_eq!(
            custom_oauth_base().unwrap(),
            None,
            "unset must mean no override"
        );
        unsafe { env::set_var("CLAUDE_CODE_CUSTOM_OAUTH_URL", "") };
        assert_eq!(
            custom_oauth_base().unwrap(),
            None,
            "legacy's gate is `if (oauthBaseUrl)` — an empty value is falsy and \
             skips the branch entirely, it is not a throw"
        );
        for base in [
            "https://beacon.claude-ai.staging.ant.dev",
            "https://claude.fedstart.com",
            "https://claude-staging.fedstart.com",
        ] {
            unsafe { env::set_var("CLAUDE_CODE_CUSTOM_OAUTH_URL", base) };
            assert_eq!(
                custom_oauth_base().unwrap().as_deref(),
                Some(base),
                "approved base must be accepted verbatim: {base}"
            );
            // …and with one trailing slash stripped, which is the ONLY variation
            // legacy tolerates (`oauthBaseUrl.replace(/\/$/, '')`).
            unsafe { env::set_var("CLAUDE_CODE_CUSTOM_OAUTH_URL", format!("{base}/")) };
            assert_eq!(
                custom_oauth_base().unwrap().as_deref(),
                Some(base),
                "a single trailing slash must be stripped and then match: {base}/"
            );
        }
    }

    #[test]
    fn custom_oauth_base_rejects_lookalike_hosts() {
        // The classic allowlist mistake, and the brief's hard stop: a PREFIX match
        // accepts every value below, because each starts with a string on the list.
        // The whole-string comparison in `custom_oauth_base` is what refuses them.
        let _guard = env_guard();
        let _scrub = scrub_env();
        for value in [
            // Appended label — a prefix match, or a hostname suffix match, takes it.
            "https://claude.fedstart.com.evil.test",
            "https://claude.fedstart.com.attacker.example/v1",
            // Prepended label — a `contains()`-style match takes it.
            "https://evil.claude.fedstart.com",
            // Path-shaped suffix — a starts_with on the host, or a `contains`, takes it.
            "https://claude.fedstart.com.evil.test/",
            // Downgraded scheme: the approved list is https-only, and cleartext would
            // send the refresh token that lands in TOKEN_URL's POST body in the clear.
            "http://claude.fedstart.com",
            // Approved host, unapproved port.
            "https://claude.fedstart.com:8443",
            // Case is NOT normalised: legacy compares literals against literals.
            "HTTPS://claude.fedstart.com",
            "https://Claude.FedStart.com",
            // Whitespace: legacy's truthiness test passes on " ", and the trimmed
            // comparison the pins use would take it — legacy does not trim here.
            " ",
            // TWO trailing slashes: `replace(/\/$/, '')` removes one, so this is
            // `…com/` and is not on the list.
            "https://claude.fedstart.com//",
            // A near-miss host that is not on the list at all.
            "https://claude.fedstart.co",
        ] {
            unsafe { env::set_var("CLAUDE_CODE_CUSTOM_OAUTH_URL", value) };
            assert!(
                custom_oauth_base().is_err(),
                "must NOT be accepted as an OAuth destination override: {value:?}"
            );
        }
    }

    #[test]
    fn custom_oauth_base_throws_legacy_s_verbatim_message() {
        // A FedStart operator greps for this string. Legacy's text
        // (`src/constants/oauth.ts:205`) is the exact sentence, period included —
        // and it does NOT echo the rejected value, so the pin below checks that too.
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com.evil.test",
            )
        };
        let err = custom_oauth_base()
            .expect_err("an unapproved base must throw")
            .to_string();
        assert_eq!(
            err, "CLAUDE_CODE_CUSTOM_OAUTH_URL is not an approved endpoint.",
            "message must match legacy's verbatim, got: {err}"
        );
    }

    #[test]
    fn approved_custom_base_rewrites_the_destinations_legacy_rewrites() {
        // Legacy's custom-base branch (`src/constants/oauth.ts:208-221`) rebuilds
        // each URL from `base`. This port has no consumer for four of the ten names
        // it rewrites (API_KEY_URL, ROLES_URL and the two success URLs are read by
        // nobody in rust/ — see NOTES), so the three it does build are pinned here
        // as STRINGS. No request is made: an approved base is a real public host,
        // so the only way to test the rewrite safely is to test the value and never
        // dial it.
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com/",
            )
        };
        let base = custom_oauth_base().unwrap().unwrap();
        assert_eq!(base, "https://claude.fedstart.com");
        assert_eq!(
            configured_token_url().unwrap(),
            "https://claude.fedstart.com/v1/oauth/token",
            "oauth.ts:214"
        );
        assert_eq!(
            resolve_authorize_url(&Some(base.clone())).unwrap(),
            "https://claude.fedstart.com/oauth/authorize",
            "oauth.ts:211-212 (CONSOLE_ and CLAUDE_AI_ collapse onto this path)"
        );
        assert_eq!(
            resolve_manual_redirect_url(&Some(base.clone())),
            "https://claude.fedstart.com/oauth/code/callback",
            "oauth.ts:219"
        );
        // And with no custom base the production defaults still stand, so this
        // cannot regress into requiring the variable.
        unsafe { env::remove_var("CLAUDE_CODE_CUSTOM_OAUTH_URL") };
        assert_eq!(
            configured_token_url().unwrap(),
            "https://platform.claude.com/v1/oauth/token"
        );
        assert_eq!(
            resolve_authorize_url(&None).unwrap(),
            "https://claude.com/cai/oauth/authorize"
        );
        assert_eq!(
            resolve_manual_redirect_url(&None),
            "https://platform.claude.com/oauth/code/callback"
        );
    }

    #[test]
    fn rust_only_pins_still_win_over_an_approved_base() {
        // The brief's stop condition, pinned as behaviour: the three Rust-only
        // overrides (all with 0 hits in src/) are NOT narrowed by the allowlist,
        // and an explicit pin still beats a custom base exactly as it did before.
        // Staging/on-prem users rely on these; refusing them would be a product
        // decision, not a parity fix.
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                "https://idp.example.test/v1/oauth/token",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_AUTHORIZE_URL",
                "https://idp.example.test/oauth/authorize",
            );
        }
        assert_eq!(
            configured_token_url().unwrap(),
            "https://idp.example.test/v1/oauth/token",
            "the pin must win over the approved base"
        );
        assert_eq!(
            resolve_authorize_url(&custom_oauth_base().unwrap()).unwrap(),
            "https://idp.example.test/oauth/authorize",
            "the pin must win over the approved base"
        );
        // A non-approved destination is still reachable on the pin leg: that is the
        // escape hatch's purpose, and it is why the allowlist gates only the base.
        assert!(validate_oauth_endpoint("https://idp.example.test/v1/oauth/token").is_ok());
    }

    #[test]
    fn unapproved_custom_base_throws_even_when_a_pin_would_have_been_used() {
        // Legacy's throw sits in `getOauthConfig()` ahead of every per-field
        // override, so a bad `CLAUDE_CODE_CUSTOM_OAUTH_URL` fails the config read
        // regardless of which field a caller would have taken. A pin-only
        // short-circuit here would let an operator run on with a base that was
        // silently rejected, which is the fail-open this closes.
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com.evil.test",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                "https://idp.example.test/v1/oauth/token",
            );
        }
        let err = configured_token_url()
            .expect_err("a pin must not rescue an unapproved base")
            .to_string();
        assert_eq!(
            err,
            "CLAUDE_CODE_CUSTOM_OAUTH_URL is not an approved endpoint."
        );
    }

    #[test]
    fn oauth_config_file_suffix_stays_ungated_as_legacy_has_it() {
        // The Part B question, answered by the spec rather than by taste. Legacy
        // reads the variable TWICE and differently: `fileSuffixForOauthConfig`
        // (`src/constants/oauth.ts:18-21`) returns '-custom-oauth' for ANY truthy
        // value with no allowlist check, while `getOauthConfig` (`:200-207`) gates
        // the URLs and throws. So an unapproved value legitimately names a
        // credential file while refusing to point a login at it. Gating the suffix
        // would be a third behaviour neither file has.
        let _guard = env_guard();
        let _scrub = scrub_env();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com",
            )
        };
        assert_eq!(oauth_config_file_suffix(), "-custom-oauth");
        assert!(custom_oauth_base().is_ok(), "and it is approved");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://unapproved.example.test",
            )
        };
        assert_eq!(
            oauth_config_file_suffix(),
            "-custom-oauth",
            "suffix follows legacy: ungated, so an unapproved value still names \
             the file even though the destination gate throws on it"
        );
        assert!(
            custom_oauth_base().is_err(),
            "…while the destination gate does refuse that same value"
        );
    }

    #[test]
    fn pinned_redirect_uri_is_carried_encoded_and_the_allowlist_deliberately_skips_it() {
        // Part B's judgement call, recorded as an executable claim rather than as
        // prose. `CLAUDE_CODE_OAUTH_REDIRECT_URI` is the third leg, and it is NOT
        // given the 3-host allowlist. That is not an oversight carried over from
        // before this lane: it is decided here, on three grounds, of which the
        // first two are measurable and are pinned below.
        //
        // (1) It is not a legacy control to port. Legacy never accepts an
        //     operator-supplied redirect URI at all — `CLAUDE_CODE_OAUTH_REDIRECT_URI`
        //     has 0 hits in `src/` (measured this lane), and its `redirect_uri` is
        //     always self-computed as either the loopback callback or
        //     `MANUAL_REDIRECT_URL` (`src/services/oauth/client.ts:76,:118`).
        //     `ALLOWED_OAUTH_BASE_URLS` in the spec gates a DESTINATION variable
        //     (`CLAUDE_CODE_CUSTOM_OAUTH_URL`), so extending it here would be
        //     inventing a control, and the brief's own stop rule says there is no
        //     legacy behaviour to preserve on the Rust-only legs.
        // (2) The spec's control for this value is server-side, and the port
        //     already depends on it: RFC 6749 §3.1.2.2 makes the AUTHORIZATION
        //     SERVER refuse an unregistered `redirect_uri`, and `client.ts:79`'s
        //     own comment records that an exact-match failure is the server's
        //     `invalid_grant`. A client-side host allowlist cannot substitute for
        //     that check, and would be bypassed by any allowlisted host with an
        //     open redirect — i.e. it would cost a working configuration and buy
        //     nothing the IdP does not already enforce.
        // (3) It cannot describe the flow's own default: the automatic capture
        //     redirects to `http://localhost:<ephemeral>/callback`, a cleartext
        //     per-run value no static base list can express, so the rule would
        //     need a carve-out on its first day.
        //
        // What the leg DOES need is that the value cannot escape its slot, and
        // that is what this pins: both sinks encode it.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let hostile = "https://x.test/cb?a=1&inject=2#frag";
        let url = build_authorize_url(
            "https://claude.com/cai/oauth/authorize",
            "client-1",
            hostile,
            "user:profile",
            "challenge-1",
            "state-1",
        )
        .expect("authorize URL must build");
        let parsed = reqwest::Url::parse(&url).expect("built URL must parse");
        let sent = parsed
            .query_pairs()
            .find(|(name, _)| name == "redirect_uri")
            .expect("redirect_uri must be present")
            .1
            .to_string();
        // The hostile value round-trips as ONE parameter: `&inject=2` did not
        // become a second query pair, and `#frag` did not become a fragment.
        assert_eq!(sent, hostile, "the value must be preserved verbatim");
        assert!(
            !url.contains("&inject=2"),
            "an & must be percent-encoded, not passed through: {url}"
        );
        assert!(
            parsed.fragment().is_none(),
            "a # in the value must not create a URL fragment: {url}"
        );
        assert_eq!(
            parsed.query_pairs().count(),
            8,
            "exactly the eight parameters build_authorize_url appends, no injection"
        );
        // And the consequence of grounds (1)-(3), pinned so the split cannot be
        // "tidied" into one allowlist later: with an unapproved destination base
        // AND an unlisted redirect host both set, the base is refused by the gate
        // while the redirect leg accepts its host without question — the two legs
        // are governed by different rules on purpose.
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com.evil.test",
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_REDIRECT_URI",
                "https://jump-host.internal.test/cb",
            );
        }
        assert!(
            custom_oauth_base().is_err(),
            "the destination leg keeps its gate"
        );
        let through = build_authorize_url(
            "https://claude.com/cai/oauth/authorize",
            "client-1",
            &env::var("CLAUDE_CODE_OAUTH_REDIRECT_URI").unwrap(),
            "user:profile",
            "challenge-1",
            "state-1",
        )
        .expect("an unlisted redirect host must still build, by decision not accident");
        assert!(
            through.contains("redirect_uri=https%3A%2F%2Fjump-host.internal.test%2Fcb"),
            "the unlisted redirect host is carried, ungated: {through}"
        );
    }

    #[test]
    fn authorize_destination_allows_loopback_http_and_refuses_other_cleartext() {
        // The carve-out spelled out, because "HTTP is allowed only for localhost"
        // is only safe if the set of names it accepts is the set a browser can be
        // pointed at locally. All four are the `url` crate's own `host_str()`
        // forms, and the IPv6 bracketed spelling is what parse actually yields for
        // `http://[::1]:4000/` — a bare `::1` here would test a shape the parser
        // never produces.
        for value in [
            "http://localhost:4000/oauth/authorize",
            "http://localhost/oauth/authorize",
            "http://127.0.0.1:4000/oauth/authorize",
            "http://[::1]:4000/oauth/authorize",
        ] {
            assert!(
                validate_oauth_authorize_destination(value).is_ok(),
                "loopback cleartext must stay reachable: {value}"
            );
        }
        // And the near-misses must NOT be swept in by a looser rule: a host that
        // merely ends in, starts with, or contains the loopback name is still a
        // remote host. This is the shape that turns a carve-out into a bypass.
        for value in [
            "http://evil-localhost:4000/oauth/authorize",
            "http://localhost.evil.test/oauth/authorize",
            "http://not127.0.0.1/oauth/authorize",
            "http://idp.internal.test:8080/oauth/authorize",
            "http://10.0.0.5:8080/oauth/authorize",
        ] {
            assert!(
                validate_oauth_authorize_destination(value).is_err(),
                "non-loopback cleartext must be refused: {value}"
            );
        }
        // HTTPS to any host is still fine — the rule is about cleartext, not about
        // trust, and the authorize leg carries no credential.
        assert!(
            validate_oauth_authorize_destination("https://idp.example.test/oauth/authorize")
                .is_ok()
        );
    }
    #[test]
    fn authorize_destination_refuses_non_web_schemes_and_credentials() {
        // What the guard is actually for, measured before writing it:
        // `Url::parse("javascript:alert(1)")` succeeds (scheme `javascript`,
        // host `None`) and `query_pairs_mut` appends to it, so the only check on
        // `CLAUDE_CODE_OAUTH_AUTHORIZE_URL` used to be "does it parse" — and the
        // result was printed and handed to `rundll32 url,OpenURL <url>` as one
        // literal argument.
        for value in [
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///C:/Windows/System32/calc.exe",
            "ftp://idp.example.test/oauth/authorize",
            "vbscript:msgbox(1)",
        ] {
            assert!(
                validate_oauth_authorize_destination(value).is_err(),
                "non-web scheme should be refused: {value}"
            );
        }
        // An embedded authority on a URL that will be opened is refused, and a
        // scheme with no host cannot be a destination at all.
        assert!(
            validate_oauth_authorize_destination("https://user:pw@idp.example.test/oauth").is_err()
        );
        // Measured parse errors, kept as asserts so a `url` crate upgrade that
        // starts accepting these is noticed here rather than in the flow:
        // `Url::parse("http:")` and `Url::parse("https://")` both fail with
        // "empty host", and a relative URL fails to parse.
        assert!(validate_oauth_authorize_destination("http:").is_err());
        assert!(validate_oauth_authorize_destination("https://").is_err());
        assert!(validate_oauth_authorize_destination("/oauth/authorize").is_err());
    }

    #[test]
    fn bad_authorize_url_env_fails_closed_without_opening_or_reaching_anything() {
        // The reachable-from-the-CLI half: a poisoned
        // `CLAUDE_CODE_OAUTH_AUTHORIZE_URL` must be refused by `auth login`
        // itself, before the URL is printed and before any exchange. Containment
        // is by construction, not by trust in the ordering — the token URL is
        // pinned to port 1, where nothing can listen, so if this guard ever
        // regressed and the flow fell through, the test fails on a connection
        // error. It cannot reach `platform.claude.com`, the default the scrubbed
        // environment would otherwise hand it.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let old_auth = env::var_os("CLAUDE_CODE_OAUTH_AUTHORIZE_URL");
        let old_token = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        unsafe {
            env::set_var("CLAUDE_CODE_OAUTH_AUTHORIZE_URL", "javascript:alert(1)");
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                "http://127.0.0.1:1/v1/oauth/token",
            );
        }
        let result = with_config_dir(dir.path(), || {
            manual_login_with_mode(Some("code-1".into()), false)
        });
        restore_env("CLAUDE_CODE_OAUTH_AUTHORIZE_URL", old_auth);
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_token);
        let err = result.expect_err("a javascript: authorize URL must not be accepted");
        let text = err.to_string();
        assert!(
            text.contains("must use HTTP or HTTPS"),
            "error should name the scheme rule it hit, not a later failure: {text}"
        );
        assert!(
            !dir.path().join("oauth.json").exists(),
            "a refused login must not persist a credential"
        );
    }

    #[test]
    fn override_authorize_url_reaches_the_user_with_its_query_appended_to() {
        // Positive half of the same rule: a legitimate staging/on-prem authorize
        // host must survive into the URL the operator is sent, with the flow's own
        // parameters appended *after* the operator's. No browser is opened —
        // `browser_command` returns data precisely so this is assertable, and
        // `CodeCapture::Supplied` never calls `open_browser`.
        let url = build_authorize_url(
            "https://authorize.staging.internal.test/oauth/authorize?prompt=login",
            "test-client",
            "http://localhost:4312/callback",
            "user:inference",
            "challenge-1",
            "state-1",
        )
        .unwrap();
        assert!(url.starts_with("https://authorize.staging.internal.test/oauth/authorize?"));
        assert!(
            url.contains("prompt=login&"),
            "operator query must lead: {url}"
        );
        let parsed = reqwest::Url::parse(&url).unwrap();
        let names: Vec<String> = parsed
            .query_pairs()
            .map(|(name, _)| name.into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "prompt",
                "code",
                "client_id",
                "response_type",
                "redirect_uri",
                "scope",
                "code_challenge",
                "code_challenge_method",
                "state"
            ],
            "append-after-the-operator-query is the measured behaviour: {names:?}"
        );
        // The value the user is handed still reaches the opener as one argument.
        let (program, args) = browser_command(&url);
        assert_eq!(args.last().map(String::as_str), Some(url.as_str()));
        assert!(program != "cmd" && program != "powershell");
    }

    /// Drive one callback request through the same two pieces the automatic
    /// branch uses — a listener bound on `("localhost", 0)` and
    /// [`receive_oauth_callback`] — and return what that call yielded.
    ///
    /// The return type is spelled out rather than written `Result<..>`: this is
    /// the same type, but naming it here does not depend on whether a glob
    /// import reaches the parent's private `use anyhow::Result`.
    ///
    /// The client always reads the response to EOF before closing, with a
    /// timeout so a rejection (where the handler returns without writing a page)
    /// ends at the socket close rather than hanging. The ordering matters: write
    /// then drop without reading makes Windows send an RST, which can discard the
    /// very request the handler is about to read, so a "rejects a bad state"
    /// assertion could pass because the request never arrived rather than because
    /// the state check worked. Reading to completion first is what makes each
    /// rejection below mean what it claims.
    fn capture_once(
        request: Vec<u8>,
        expected_state: &str,
    ) -> std::result::Result<String, anyhow::Error> {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        // Connect to the listener's resolved socket address rather than
        // resolving a hostname a second time: on Windows that second lookup
        // can select the other address family, leaving the listener waiting
        // forever for a callback the client thread failed to deliver. The
        // callback parser itself is host-agnostic; production supplies the
        // localhost-bound listener from `automatic_oauth_login`.
        let address = listener.local_addr().unwrap();
        let browser = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            stream.write_all(&request).unwrap();
            let mut served = String::new();
            let mut buffer = [0u8; 512];
            while let Ok(size) = std::io::Read::read(&mut stream, &mut buffer) {
                if size == 0 {
                    break;
                }
                served.push_str(&String::from_utf8_lossy(&buffer[..size]));
            }
            drop(stream);
            served
        });
        let outcome = receive_oauth_callback(&listener, expected_state);
        // `receive_oauth_callback` already dropped the accepted stream (its
        // `bail!` paths return from the function too), so the client sees EOF
        // here. Closing the listener as well means the read loop never waits for
        // its timeout even if that changes; the timeout is the backstop, not the
        // mechanism that makes a rejection case terminate.
        drop(listener);
        let served = browser.join().unwrap();
        assert_eq!(
            served.starts_with("HTTP/1.1 200 OK"),
            outcome.is_ok(),
            "the browser is served a success page exactly when the code is \
             accepted (served: {served:?})"
        );
        outcome
    }

    #[test]
    fn automatic_capture_binds_localhost_and_rejects_a_bad_callback() {
        // This is the branch plain `codeness auth login` takes (`CodeCapture::
        // Automatic`, :503-509), and until now it was the one covered path no
        // test had ever driven: `oauth_callback_listener_validates_state_and_code`
        // binds `127.0.0.1` and asserts only the accepting half, and
        // `browser_flow_still_succeeds_end_to_end_against_loopback_fixture`
        // supplies a code, so neither ever bound the production listener or saw a
        // rejection. Pinned here: the listener binds the host *name* `localhost`
        // (legacy `client.ts:79` registers `http://localhost:${port}/callback`,
        // and an exact-match drift is the server's `invalid_grant`), the success
        // page is served, and each abuse/denial callback is refused *for its own
        // reason* — the assertions below match the specific error text, so a
        // request that never reached the parser could not pass for one that did.
        let accepted = capture_once(
            b"GET /callback?code=code-auto&state=state-auto HTTP/1.1\r\nHost: localhost\r\n\r\n"
                .to_vec(),
            "state-auto",
        );
        assert_eq!(accepted.unwrap(), "code-auto");

        // Wrong state: the code is never handed to the exchange.
        let forged = capture_once(
            b"GET /callback?code=code-auto&state=forged HTTP/1.1\r\nHost: localhost\r\n\r\n"
                .to_vec(),
            "state-auto",
        );
        assert!(
            forged
                .as_ref()
                .is_err_and(|error| error.to_string().contains("state did not match")),
            "a callback carrying the wrong state must be refused by the state \
             check, not incidentally: {forged:?}"
        );

        // No code at all (the consent screen can hand back only an error).
        let empty = capture_once(
            b"GET /callback?state=state-auto HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            "state-auto",
        );
        assert!(
            empty.as_ref().is_err_and(|error| error
                .to_string()
                .contains("did not contain an authorization code")),
            "a callback with no code must be refused for that reason: {empty:?}"
        );

        // An authorization *error* is reported as a failure, not surfaced as a
        // code to exchange (`:683-697`). The description is percent-encoded
        // because that is what the callback carries; `Url::query_pairs()` is
        // `form_urlencoded::parse`, which decodes `%20` *and* `+` to a space
        // (`decode` calls `replace_plus` first), so either spelling arrives as
        // "user said no".
        let denied = capture_once(
            b"GET /callback?error=access_denied&error_description=user%20said%20no&state=state-auto HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            "state-auto",
        );
        assert!(
            denied
                .as_ref()
                .is_err_and(|error| error.to_string().contains("user said no")),
            "the provider's description should reach the operator: {denied:?}"
        );
        // Same sentence spelled the form-urlencoded way, to keep that claim an
        // observed fact rather than a comment about the crate's internals.
        let denied_plus = capture_once(
            b"GET /callback?error=access_denied&error_description=user+said+no&state=state-auto HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
            "state-auto",
        );
        assert!(
            denied_plus
                .as_ref()
                .is_err_and(|error| error.to_string().contains("user said no")),
            "`+` must decode to a space like %20 does: {denied_plus:?}"
        );
    }

    #[test]
    fn browser_flow_still_succeeds_end_to_end_against_loopback_fixture() {
        // Scope note, because the name reads broader than the body: the code here
        // is *supplied*, so this is `CodeCapture::Supplied` (:536-539) and no
        // listener is bound. What it proves is the back half of the browser flow
        // — the authorize URL is built, the code is exchanged with the PKCE
        // verifier, and the result is the credential `config.rs:423-439` then
        // reads back. The front half (the loopback listener and its validation) is
        // `automatic_capture_binds_localhost_and_rejects_a_bad_callback`.
        // `open_browser` is the step neither test runs; it is a process launch,
        // not a wire behaviour.
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let token_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = token_listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = token_listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let size = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..size]);
            assert!(request.contains("\"grant_type\":\"authorization_code\""));
            assert!(request.contains("\"code_verifier\""));
            let body = r#"{"access_token":"browser-access","expires_in":3600,"scope":"user:inference","refresh_token":"browser-refresh"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let old_url = env::var_os("CLAUDE_CODE_OAUTH_TOKEN_URL");
        let old_redirect = env::var_os("CLAUDE_CODE_OAUTH_REDIRECT_URI");
        let old_scopes = env::var_os("CLAUDE_CODE_OAUTH_SCOPES");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("http://{address}/v1/oauth/token"),
            );
            env::set_var(
                "CLAUDE_CODE_OAUTH_REDIRECT_URI",
                "https://redirect.example.test/callback",
            );
            env::remove_var("CLAUDE_CODE_OAUTH_SCOPES");
        }
        with_config_dir(dir.path(), || {
            manual_login_with_mode(Some("code-browser".into()), false).unwrap();
        });
        restore_env("CLAUDE_CODE_OAUTH_TOKEN_URL", old_url);
        restore_env("CLAUDE_CODE_OAUTH_REDIRECT_URI", old_redirect);
        restore_env("CLAUDE_CODE_OAUTH_SCOPES", old_scopes);
        server.join().unwrap();

        // And the written credential is the one the provider reads back.
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(status.logged_in);
        assert!(status.oauth_supported);
        assert_eq!(status.auth_method, "stored_credentials");
    }

    #[test]
    fn logout_preserves_unowned_credential_files_and_config() {
        let _guard = env_guard();
        // logout_command prints any configured env sources; scrub so the host
        // shell's credentials cannot change what this test observes.
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        let credentials = dir.path().join(".credentials.json");
        let config = dir.path().join("config.json");
        fs::write(&credentials, r#"{"codeness":"credential"}"#).unwrap();
        fs::write(&config, r#"{"model":"keep"}"#).unwrap();
        with_config_dir(dir.path(), || {
            logout_command(&[]).unwrap();
        });
        // Rust currently stores no persistent credential file. Logout must not
        // guess ownership of generic legacy credential filenames.
        assert!(credentials.exists());
        assert!(config.exists());
    }

    /// Legacy `authLogout` (`src/cli/handlers/auth.ts:321-329`) calls
    /// `performLogout`, and its `clearAuthRelatedCaches` deletes
    /// `<legacy_home>/remote-settings.json` via `clearRemoteManagedSettingsCache`.
    /// The slash `/logout` already does this; the CLI verb did not.
    #[test]
    fn auth_logout_unlinks_the_remote_managed_settings_cache() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let codeness = dir.path().join("codeness");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&codeness).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        // SAFETY: `env_guard` serializes the process-global environment; the
        // values are restored below and `scrub_env` restores the host's.
        unsafe {
            env::set_var("CODENESS_CONFIG_DIR", &codeness);
            env::set_var("CLAUDE_CONFIG_DIR", &legacy);
        }
        let remote = crate::remote_settings_sync::settings_path(&legacy);
        fs::write(&remote, r#"{"model":"stale-remote-policy"}"#).unwrap();
        let untouched = legacy.join("settings.json");
        fs::write(&untouched, r#"{"model":"local"}"#).unwrap();

        let outcome = logout_command(&[]);
        restore_env("CODENESS_CONFIG_DIR", None);
        restore_env("CLAUDE_CONFIG_DIR", None);
        outcome.unwrap();

        assert!(
            !remote.exists(),
            "`codeness auth logout` must unlink the remote managed settings cache"
        );
        assert!(
            untouched.exists(),
            "auth logout must not delete unrelated legacy-home files"
        );
    }

    /// `clearAuthRelatedCaches` ends with `clearPolicyLimitsCache`
    /// (`src/commands/logout/logout.tsx:69-71`), which unlinks
    /// `<claude config home>/policy-limits.json` (`index.ts:595-608`). The CLI
    /// verb used to leave that organization-policy cache behind, so a console
    /// login after a logout could still see the previous account's limits.
    #[test]
    fn auth_logout_unlinks_the_policy_limits_cache() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        let codeness = dir.path().join("codeness");
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&codeness).unwrap();
        fs::create_dir_all(&legacy).unwrap();
        // SAFETY: `env_guard` serializes the process-global environment; the
        // values are restored below and `scrub_env` restores the host's.
        unsafe {
            env::set_var("CODENESS_CONFIG_DIR", &codeness);
            env::set_var("CLAUDE_CONFIG_DIR", &legacy);
        }
        let policy = crate::policy_limits::cache_path(&legacy);
        fs::write(
            &policy,
            r#"{"restrictions":{"forceLoginMethod":"claudeai"}}"#,
        )
        .unwrap();
        let untouched = legacy.join("settings.json");
        fs::write(&untouched, r#"{"model":"local"}"#).unwrap();

        let outcome = logout_command(&[]);
        restore_env("CODENESS_CONFIG_DIR", None);
        restore_env("CLAUDE_CONFIG_DIR", None);
        outcome.unwrap();

        assert!(
            !policy.exists(),
            "`codeness auth logout` must unlink the policy-limits cache"
        );
        assert!(
            untouched.exists(),
            "auth logout must not delete unrelated legacy-home files"
        );
    }

    #[test]
    fn unsafe_profile_env_name_is_ignored() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"providers":[{"id":"x","api_format":"anthropic","api_key_env":"BAD-NAME"}]}"#,
        )
        .unwrap();
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert_eq!(status.api_key_source, None);
    }

    #[test]
    fn provider_without_current_id_is_not_treated_as_active() {
        // This test asserts api_key_source == None, which only holds when the
        // built-in candidate names (CODENESS_API_KEY, ANTHROPIC_API_KEY,
        // OPENAI_API_KEY) are absent — a host that exports them must not turn
        // this assertion red.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.json"),
            r#"{"api_format":"anthropic","providers":[{"id":"proxy","api_format":"openai","api_key_env":"CODENESS_UNUSED_PROFILE_KEY"}]}"#,
        )
        .unwrap();
        let old = env::var_os("CODENESS_UNUSED_PROFILE_KEY");
        unsafe { env::set_var("CODENESS_UNUSED_PROFILE_KEY", "profile-secret") };
        let status = with_config_dir(dir.path(), inspect).unwrap();
        restore_env("CODENESS_UNUSED_PROFILE_KEY", old);
        assert_eq!(status.api_provider, "anthropic");
        assert_eq!(status.api_key_source, None);
    }

    // ---- apiKeySource provenance port (auth.ts:227-352) -------------------

    struct ProvenanceDirs {
        codeness: tempfile::TempDir,
        legacy: tempfile::TempDir,
        cwd: tempfile::TempDir,
        managed: tempfile::TempDir,
    }

    impl ProvenanceDirs {
        fn new() -> Self {
            Self {
                codeness: tempfile::tempdir().unwrap(),
                legacy: tempfile::tempdir().unwrap(),
                cwd: tempfile::tempdir().unwrap(),
                managed: tempfile::tempdir().unwrap(),
            }
        }

        fn paths(&self) -> crate::config::SettingsPaths {
            crate::config::SettingsPaths::from_parts(
                self.codeness.path(),
                self.legacy.path(),
                self.cwd.path(),
                self.managed.path(),
            )
        }

        fn with_codeness_settings(&self, contents: &str) {
            fs::write(self.codeness.path().join("settings.json"), contents).unwrap();
        }

        fn with_legacy_global(&self, contents: &str) {
            fs::write(self.legacy.path().join(".claude.json"), contents).unwrap();
        }

        fn with_credentials(&self, contents: &str) {
            fs::write(self.legacy.path().join(".credentials.json"), contents).unwrap();
        }
    }

    fn provenance(dirs: &ProvenanceDirs, bare: bool, prefer_third_party: bool) -> AnthropicApiKey {
        anthropic_api_key_with_source(bare, prefer_third_party, &dirs.paths())
            .expect("provenance port should not fail outside the CI-test branch")
    }

    #[test]
    fn provenance_bare_without_anything_is_none() {
        // auth.ts:236-249 — bare short-circuits to `none` with no DOGE_API_KEY
        // and no flag-source apiKeyHelper, never touching the credential
        // stores (probed: CLAUDE_CODE_SIMPLE=1 with no key prints
        // `{"source":"none","keyIsNull":true}`).
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        dirs.with_legacy_global(r#"{"primaryApiKey":"managed-should-be-ignored"}"#);
        let result = provenance(&dirs, true, false);
        assert_eq!(result.source, "none");
        assert_eq!(result.key, None);
    }

    #[test]
    fn provenance_bare_prefers_doge_env_over_configured_helper() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        dirs.with_codeness_settings(r#"{"apiKeyHelper":"echo helper-key"}"#);
        unsafe { env::set_var("DOGE_API_KEY", "bare-env-key") };
        let result = provenance(&dirs, true, false);
        // Bare mode reads the helper from the flag source only (auth.ts:240,
        // :359-365), so a settings-file helper must not even surface here.
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(result.key.as_deref(), Some("bare-env-key"));
    }

    #[test]
    fn provenance_bare_flag_settings_helper_is_api_key_helper() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        // The cold state asserted below is now a STATE, not an inevitability:
        // `Settings::load` warms this process-global helper cache (B12), so a
        // sibling test that ever runs a helper would otherwise decide this
        // assertion by test order. Cleared explicitly rather than assumed.
        clear_api_key_helper_cache();
        let dirs = ProvenanceDirs::new();
        let helper_file = dirs.cwd.path().join("flag-settings.json");
        fs::write(&helper_file, r#"{"apiKeyHelper":"echo helper-key"}"#).unwrap();
        let paths = crate::config::SettingsPaths {
            flag: Some(crate::config::FlagSettings::File(helper_file)),
            ..dirs.paths()
        };
        let result = anthropic_api_key_with_source(true, false, &paths).unwrap();
        // `auth.ts:240-247`: bare mode reports source `apiKeyHelper` and hands
        // back the sync cache, which is cold here — legacy's cold read is the
        // same null key.
        assert_eq!(result.source, "apiKeyHelper");
        assert_eq!(result.key, None);
    }

    #[test]
    fn provenance_nonbare_approved_env_key_is_doge_source() {
        // auth.ts:303-313 — an env key only counts before the helper/keychain
        // when its last-20-chars token is in `customApiKeyResponses.approved`.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("DOGE_API_KEY", "sk-ant-approved-key-0123456789abcdefghij") };
        let suffix = normalize_api_key_for_config("sk-ant-approved-key-0123456789abcdefghij");
        assert_eq!(suffix, "0123456789abcdefghij");
        dirs.with_legacy_global(
            &serde_json::json!({
                "customApiKeyResponses": {"approved": [suffix]}
            })
            .to_string(),
        );
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(
            result.key.as_deref(),
            Some("sk-ant-approved-key-0123456789abcdefghij")
        );
    }

    #[test]
    fn provenance_nonbare_unapproved_env_key_falls_through_to_managed_key() {
        // Unapproved env key (auth.ts:303 check fails), no helper →
        // `primaryApiKey` from the global config wins (auth.ts:343-346 →
        // :1084-1089) with source `/login managed key`.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("DOGE_API_KEY", "sk-ant-unapproved-key") };
        dirs.with_legacy_global(r#"{"primaryApiKey":"managed-login-key"}"#);
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "/login managed key");
        assert_eq!(result.key.as_deref(), Some("managed-login-key"));
    }

    #[test]
    fn provenance_nonbare_api_key_helper_beats_managed_key() {
        // auth.ts:324-341 runs before the config/keychain read; a configured
        // helper returns source apiKeyHelper even when primaryApiKey exists.
        let _guard = env_guard();
        let _scrub = scrub_env();
        // Cold asserted, not inherited — see the same call in
        // `provenance_bare_flag_settings_helper_is_api_key_helper`. Without it
        // this assertion depends on whether some other test warmed the
        // process-global helper cache first.
        clear_api_key_helper_cache();
        let dirs = ProvenanceDirs::new();
        dirs.with_codeness_settings(r#"{"apiKeyHelper":"echo helper-key"}"#);
        dirs.with_legacy_global(r#"{"primaryApiKey":"managed-login-key"}"#);
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "apiKeyHelper");
        assert_eq!(
            result.key, None,
            "a cold helper cache yields a null key, which is what legacy's sync \
             read returns in the same state (auth.ts:337-340)"
        );
    }

    #[test]
    fn provenance_nonbare_nothing_configured_is_none() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "none");
        assert_eq!(result.key, None);
    }

    #[test]
    fn provenance_ci_test_branch_throws_without_env_credentials() {
        // auth.ts:279-287. Probe-confirmed: NODE_ENV=test with no DOGE_API_KEY
        // and no OAuth token prints
        // `THROWS: DOGE_API_KEY or CLAUDE_CODE_OAUTH_TOKEN env var is required`
        // (.tmp-vim-probe/system-init-authsource.mts).
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("NODE_ENV", "test") };
        let error = anthropic_api_key_with_source(false, false, &dirs.paths())
            .expect_err("legacy throws in this branch");
        assert_eq!(
            error.to_string(),
            "Authentication required: set CODENESS_API_KEY (or legacy DOGE_API_KEY) or CLAUDE_CODE_OAUTH_TOKEN environment variable, or run 'codeness auth login' to authenticate"
        );
    }

    #[test]
    fn provenance_ci_test_branch_accepts_the_native_env_key() {
        // CodeNess's own key name is what its settings loader and docs use.
        // The CI/test branch must resolve it, or a run whose transport is
        // already authenticated fails its system/init provenance probe.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe {
            env::set_var("NODE_ENV", "test");
            env::set_var("CODENESS_API_KEY", "ci-native-key");
        }
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(result.key.as_deref(), Some("ci-native-key"));
    }

    #[test]
    fn provenance_ci_test_branch_with_doge_env_is_doge_source() {
        // Probe-confirmed (same file): CI=1 + DOGE_API_KEY prints
        // `{"source":"DOGE_API_KEY","keyIsNull":false}`.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe {
            env::set_var("NODE_ENV", "test");
            env::set_var("DOGE_API_KEY", "ci-test-key");
        }
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(result.key.as_deref(), Some("ci-test-key"));
    }

    #[test]
    fn provenance_ci_test_branch_oauth_only_returns_none_key() {
        // auth.ts:296-300 — an OAuth token satisfies the throw guard but this
        // function returns API keys only.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe {
            env::set_var("NODE_ENV", "test");
            env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "oauth-only");
        }
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "none");
        assert_eq!(result.key, None);
    }

    #[test]
    fn provenance_persisted_custom_store_key_is_approved_like_env_key() {
        // auth.ts:257-258 folds readCustomApiStorage().apiKey into the same
        // effective key; on this host that store is the plaintext
        // `.credentials.json` providers object (customApiStorage.ts:38-57,
        // secureStorage/index.ts:10-16).
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        dirs.with_credentials(
            r#"{"customApiEndpoint":{"currentProviderId":"b","providers":[
                {"id":"a","apiKey":"stored-a-key"},
                {"id":"b","apiKey":"stored-b-key"}
            ]}}"#,
        );
        dirs.with_legacy_global(r#"{"customApiKeyResponses":{"approved":["stored-b-key"]}}"#);
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(result.key.as_deref(), Some("stored-b-key"));
    }

    #[test]
    fn provenance_homespace_suppresses_the_doge_env_read() {
        // envUtils.ts:118-123 + auth.ts:253-255 — on homespace only the
        // persisted custom key counts, never DOGE_API_KEY.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe {
            env::set_var("USER_TYPE", "ant");
            env::set_var("COO_RUNNING_ON_HOMESPACE", "1");
            env::set_var("DOGE_API_KEY", "homespace-suppressed-key");
        }
        dirs.with_legacy_global(r#"{"primaryApiKey":"managed-login-key"}"#);
        let result = provenance(&dirs, false, false);
        assert_eq!(result.source, "/login managed key");
        assert_eq!(result.key.as_deref(), Some("managed-login-key"));
    }

    #[test]
    fn provenance_prefer_third_party_short_circuits_before_approval() {
        // auth.ts:262-267 — the non-interactive 3P path returns the effective
        // key even when the approval list was never consulted.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("DOGE_API_KEY", "unapproved-print-key") };
        let result = provenance(&dirs, false, true);
        assert_eq!(result.source, "DOGE_API_KEY");
        assert_eq!(result.key.as_deref(), Some("unapproved-print-key"));
    }

    #[test]
    fn provenance_empty_env_values_are_js_falsy() {
        // `if (process.env.DOGE_API_KEY)` is false for "" in JavaScript, even
        // though the variable is *set*; whitespace is truthy there. The port
        // must follow JS truthiness, not the trim-based `non_empty_env`.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("DOGE_API_KEY", "") };
        let result = provenance(&dirs, true, false);
        assert_eq!(result.source, "none");
    }

    // ---- turn credential gate (TUI-SPINNER root cause) ----------------------
    //
    // Legacy refuses a turn with no usable credential BEFORE the provider is
    // called. The message is `INVALID_API_KEY_ERROR_MESSAGE`
    // (`src/services/api/errors.ts:156`); the finding's environment (fake
    // `ANTHROPIC_API_KEY`/`CODENESS_API_KEY`, dead `ANTHROPIC_BASE_URL`) is a
    // legacy credential of NONE, because the fork reads `DOGE_API_KEY`, not
    // `ANTHROPIC_API_KEY` (`src/utils/auth.ts:253-255`). `turn_has_credential`
    // is the gate the turn start consults; the main.rs wiring lives in the
    // lane report's unified diff.

    /// The refusal line must be legacy's exact bytes: U+00B7 middle dot and
    /// the two spaces around it.
    #[test]
    fn turn_gate_message_is_legacy_invalid_api_key_bytes() {
        assert_eq!(NOT_LOGGED_IN_MESSAGE, "Not logged in · Please run /login");
        // 33 characters, with U+00B7 occupying two UTF-8 bytes.
        assert_eq!(NOT_LOGGED_IN_MESSAGE.len(), 34);
    }

    /// A standalone CodeNess install documents `CODENESS_API_KEY` and
    /// `ANTHROPIC_API_KEY`; either one must authorize a turn. The port used to
    /// inherit the legacy fork's refusal here, which made the TUI paint
    /// "Ready" and then answer the first prompt with "Not logged in".
    #[test]
    fn turn_gate_accepts_codeness_and_anthropic_env_keys() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        for name in ["CODENESS_API_KEY", "ANTHROPIC_API_KEY"] {
            unsafe { env::set_var(name, "sk-ant-fake-tui-parity") };
            let allowed =
                turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
            unsafe { env::remove_var(name) };
            assert!(allowed, "{name} must authorize a turn");
        }
        // Bare mode keeps its explicit, narrower contract: only DOGE_API_KEY
        // and a flag-source helper.
        unsafe { env::set_var("CODENESS_API_KEY", "sk-ant-fake-tui-parity") };
        let bare = turn_has_credential(true, false, &dirs.paths(), dirs.codeness.path(), false);
        unsafe { env::remove_var("CODENESS_API_KEY") };
        assert!(!bare, "bare mode must not adopt the generic env keys");
    }

    /// `$CLAUDE_CONFIG_DIR/.credentials.json` is Claude Code's standard
    /// credential store on this host. A user who already signed in there must
    /// not be asked to sign in again; an expired record must not be used.
    #[test]
    fn turn_gate_reuses_a_claude_code_sign_in() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        fs::write(
            claude.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "claude-code-token",
                    "expiresAt": expires_at,
                    "scopes": ["user:inference", "user:profile"]
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            false
        ));
        assert_eq!(
            upstream_oauth_token(dirs.codeness.path()).as_deref(),
            Some("claude-code-token")
        );

        // The same shape with a past expiry is not authentication.
        fs::write(
            claude.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "expired-token",
                    "expiresAt": 1_000,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            false
        ));
        assert_eq!(upstream_oauth_token(dirs.codeness.path()), None);
    }

    /// The Rust-native record owns the session; Claude Code's sign-in is only
    /// a fallback, never an override.
    #[test]
    fn codeness_oauth_record_wins_over_claude_code_home() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        fs::write(
            claude.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "claude-code-token",
                    "expiresAt": expires_at,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dirs.codeness.path().join("oauth.json"),
            serde_json::json!({
                "access_token": "codeness-token",
                "expires_at": expires_at / 1000,
                "scopes": ["user:inference"]
            })
            .to_string(),
        )
        .unwrap();

        let (record, source) = usable_oauth_record(dirs.codeness.path()).unwrap();
        assert_eq!(source, "Rust oauth.json");
        assert_eq!(record.access_token, "codeness-token");
        assert_eq!(
            upstream_oauth_token(dirs.codeness.path()).as_deref(),
            Some("claude-code-token"),
            "the upstream reader stays independent of the local record"
        );
    }

    #[test]
    fn a_rejected_native_credential_does_not_adopt_or_refresh_another_upstream_account() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let server = CountingOauthServer::start();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{}/v1/oauth/token", server.base_url),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &server.base_url);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        for native_expired in [false, true] {
            for upstream_expired in [false, true] {
                let dirs = ProvenanceDirs::new();
                let upstream = dirs.cwd.path().join("claude-home");
                fs::create_dir_all(&upstream).unwrap();
                unsafe { env::set_var("CLAUDE_CONFIG_DIR", &upstream) };
                let native_path = dirs.codeness.path().join("oauth.json");
                let native = serde_json::json!({
                    "access_token":"rejected-native-account",
                    "expires_at":if native_expired { 1 } else { now + 3600 },
                    "scopes":["user:inference"]
                })
                .to_string();
                fs::write(&native_path, &native).unwrap();
                let upstream_path = upstream.join(".credentials.json");
                let upstream_record = serde_json::json!({"claudeAiOauth":{
                    "accessToken":"unrelated-upstream-account",
                    "refreshToken":"unrelated-upstream-refresh",
                    "expiresAt":if upstream_expired { 1 } else { (now + 3600) * 1000 },
                    "scopes":["user:inference"]
                }})
                .to_string();
                fs::write(&upstream_path, &upstream_record).unwrap();
                assert_eq!(
                    refresh_stored_oauth(dirs.codeness.path(), "rejected-native-account").unwrap(),
                    None
                );
                assert_eq!(server.posts(), 0);
                assert_eq!(fs::read_to_string(native_path).unwrap(), native);
                assert_eq!(fs::read_to_string(upstream_path).unwrap(), upstream_record);
            }
        }
    }

    #[test]
    fn an_expired_native_account_refreshes_instead_of_adopting_an_upstream_account() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let server = CountingOauthServer::start();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{}/v1/oauth/token", server.base_url),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &server.base_url);
        }
        let dirs = ProvenanceDirs::new();
        let upstream = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&upstream).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &upstream) };
        write_oauth_for_lock_test(dirs.codeness.path(), "expired-native-account", 1);
        let upstream_path = upstream.join(".credentials.json");
        let upstream_record = serde_json::json!({"claudeAiOauth":{
            "accessToken":"unrelated-upstream-account",
            "expiresAt":u64::MAX,
            "scopes":["user:inference"]
        }})
        .to_string();
        fs::write(&upstream_path, &upstream_record).unwrap();
        let refreshed = refresh_stored_oauth(dirs.codeness.path(), "expired-native-account")
            .unwrap()
            .expect("the native account has its own refresh credential");
        assert_eq!(refreshed.access_token, "minted-token");
        assert_eq!(server.posts(), 1);
        assert_eq!(
            read_stored_oauth(dirs.codeness.path())
                .unwrap()
                .access_token,
            "minted-token"
        );
        assert_eq!(fs::read_to_string(upstream_path).unwrap(), upstream_record);
    }

    /// `auth logout` cannot delete Claude Code's own credential file, so it
    /// must leave a native tombstone that suppresses the borrowed sign-in until
    /// a login persists a new credential.
    #[test]
    fn logout_suppresses_upstream_credentials_until_relogin_clears_the_marker() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let expires_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        let credentials = claude.join(".credentials.json");
        fs::write(
            &credentials,
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "borrowed-logout-token",
                    "refreshToken": "borrowed-refresh",
                    "expiresAt": expires_at_ms,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert!(
            usable_oauth_record(dirs.codeness.path())
                .is_some_and(|(record, _)| record.access_token == "borrowed-logout-token")
        );
        with_config_dir(dirs.codeness.path(), || logout_command(&[])).unwrap();

        let marker = dirs.codeness.path().join(UPSTREAM_OAUTH_DISABLED_MARKER);
        assert!(marker.is_file(), "logout must persist the native tombstone");
        let marker_text = fs::read_to_string(&marker).unwrap();
        assert!(
            !marker_text.contains("borrowed-logout-token"),
            "the marker may not carry credential material: {marker_text}"
        );
        assert!(
            credentials.is_file(),
            "logout must not delete Claude Code's unowned credential file"
        );
        assert_eq!(upstream_oauth_token(dirs.codeness.path()), None);
        assert_eq!(stored_access_token(dirs.codeness.path()), None);
        assert_eq!(
            stored_subscriber_flags(dirs.codeness.path()),
            (false, false)
        );
        let status = with_config_dir(dirs.codeness.path(), inspect).unwrap();
        assert!(!status.logged_in);
        assert_eq!(status.auth_method, "none");
        assert!(!status.persistent_credentials);

        let relogin = StoredOAuth {
            access_token: "relogin-token".to_owned(),
            refresh_token: Some("relogin-refresh".to_owned()),
            expires_at: Some(expires_at_ms / 1000),
            scopes: vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        with_config_dir(dirs.codeness.path(), || persist_oauth(&relogin)).unwrap();

        assert!(
            !marker.exists(),
            "a successful login/authenticate write must clear the tombstone"
        );
        assert_eq!(
            read_stored_oauth(dirs.codeness.path())
                .unwrap()
                .access_token,
            "relogin-token"
        );
        let status = with_config_dir(dirs.codeness.path(), inspect).unwrap();
        assert!(status.logged_in);
        assert_eq!(status.auth_method, "stored_credentials");
    }

    /// The bridge and subscriber readers used to look only at the native
    /// `oauth.json`. A Claude Code-only inference credential must satisfy both,
    /// and the same source must be refreshable when it expires.
    #[test]
    fn upstream_credentials_are_visible_to_bridge_subscriber_and_refresh_paths() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let server = CountingOauthServer::start();
        unsafe {
            env::set_var(
                "CLAUDE_CODE_OAUTH_TOKEN_URL",
                format!("{}/v1/oauth/token", server.base_url),
            );
            env::set_var("CLAUDE_CODE_OAUTH_API_BASE_URL", &server.base_url);
        }
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let credentials = claude.join(".credentials.json");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        fs::write(
            &credentials,
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "upstream-bridge-token",
                    "refreshToken": "upstream-refresh",
                    "expiresAt": now_ms + 3_600_000,
                    "scopes": ["user:inference"],
                    "subscriptionType": "max"
                }
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(
            stored_access_token(dirs.codeness.path()).as_deref(),
            Some("upstream-bridge-token"),
            "the bridge token reader must accept a Claude Code-only sign-in"
        );
        assert_eq!(
            stored_subscriber_flags(dirs.codeness.path()),
            (true, false),
            "the subscriber gate must derive the tier/source from the upstream record"
        );

        fs::write(
            &credentials,
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "upstream-expired-token",
                    "refreshToken": "upstream-refresh",
                    "expiresAt": 1_000,
                    "scopes": ["user:inference"],
                    "subscriptionType": "max"
                }
            })
            .to_string(),
        )
        .unwrap();
        let refreshed = refresh_stored_oauth(dirs.codeness.path(), "upstream-expired-token")
            .unwrap()
            .expect("a Claude Code-only credential must be refreshable");
        assert_eq!(refreshed.access_token, "minted-token");
        assert_eq!(
            stored_access_token(dirs.codeness.path()).as_deref(),
            Some("minted-token"),
            "the refreshed token must be visible to the bridge reader"
        );
        assert_eq!(
            stored_subscriber_flags(dirs.codeness.path()),
            (true, false),
            "the refreshed native record must remain subscriber-visible"
        );
        assert_eq!(
            server.posts(),
            1,
            "one upstream refresh should perform exactly one token exchange"
        );
    }

    /// A parsed upstream record without `user:inference` is not a request
    /// credential, a bridge credential, or a subscriber.
    #[test]
    fn upstream_credentials_require_the_inference_scope() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let expires_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        fs::write(
            claude.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "profile-only-token",
                    "expiresAt": expires_at_ms,
                    "scopes": ["user:profile"]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(upstream_oauth_token(dirs.codeness.path()), None);
        assert_eq!(stored_access_token(dirs.codeness.path()), None);
        assert_eq!(
            stored_subscriber_flags(dirs.codeness.path()),
            (false, false)
        );
        assert!(!turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            false
        ));
    }

    /// The standalone upstream `oauth.json` is consulted first by filename, but
    /// a parsed-but-unusable record must not shadow a valid wrapped record in
    /// `.credentials.json`.
    #[test]
    fn unusable_upstream_oauth_json_does_not_mask_credentials_json() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let claude = dirs.cwd.path().join("claude-home");
        fs::create_dir_all(&claude).unwrap();
        unsafe { env::set_var("CLAUDE_CONFIG_DIR", &claude) };
        let expires_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 3_600_000;
        fs::write(
            claude.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "wrapped-valid-token",
                    "expiresAt": expires_at_ms,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        )
        .unwrap();

        for stale in [
            serde_json::json!({
                "access_token": "stale-expired-token",
                "expires_at": 1,
                "scopes": ["user:inference"]
            }),
            serde_json::json!({
                "access_token": "   ",
                "expires_at": expires_at_ms / 1000,
                "scopes": ["user:inference"]
            }),
            serde_json::json!({
                "access_token": "stale-no-scope-token",
                "expires_at": expires_at_ms / 1000,
                "scopes": ["user:profile"]
            }),
        ] {
            fs::write(claude.join("oauth.json"), stale.to_string()).unwrap();
            assert_eq!(
                upstream_oauth_token(dirs.codeness.path()).as_deref(),
                Some("wrapped-valid-token"),
                "a parsed-but-unusable oauth.json must not outrank the wrapped record"
            );
        }
    }

    #[test]
    fn turn_gate_accepts_anthropic_auth_token() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("ANTHROPIC_AUTH_TOKEN", "bearer-secret") };
        assert!(turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            false
        ));
    }

    #[test]
    fn turn_gate_accepts_claude_code_oauth_token() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN", "oauth-secret") };
        assert!(turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            false
        ));
    }

    #[test]
    fn turn_gate_reads_approved_and_unapproved_doge_env_keys_like_legacy() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let old_node = env::var_os("NODE_ENV");
        let old_ci = env::var_os("CI");
        unsafe {
            env::remove_var("NODE_ENV");
            env::remove_var("CI");
            env::set_var("DOGE_API_KEY", "unapproved-doge-key");
        }
        // Interactive legacy consults the approval list (`auth.ts:303-313`).
        let refused = turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
        // Print mode's `preferThirdPartyAuthentication` short-circuits it
        // (`auth.ts:262-267`).
        let printed = turn_has_credential(false, true, &dirs.paths(), dirs.codeness.path(), false);
        assert!(!refused, "unapproved DOGE_API_KEY is not interactive auth");
        assert!(printed, "print mode accepts it without approval");

        dirs.with_legacy_global(
            r#"{"customApiKeyResponses":{"approved":["unapproved-doge-key"]}}"#,
        );
        let approved =
            turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
        restore_env("NODE_ENV", old_node);
        restore_env("CI", old_ci);
        assert!(approved, "an approved DOGE_API_KEY is interactive auth");
    }

    #[test]
    fn turn_gate_accepts_a_configured_api_key_helper() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let old_node = env::var_os("NODE_ENV");
        let old_ci = env::var_os("CI");
        unsafe {
            env::remove_var("NODE_ENV");
            env::remove_var("CI");
        }
        dirs.with_codeness_settings(r#"{"apiKeyHelper":"echo helper-key"}"#);
        let allowed = turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
        restore_env("NODE_ENV", old_node);
        restore_env("CI", old_ci);
        assert!(allowed);
    }

    /// A configured custom provider (a stored/provider-profile credential) is
    /// a credential in its own right; `settings.api_key` was already resolved
    /// from it, and legacy's custom endpoint key is the analogue.
    #[test]
    fn turn_gate_accepts_a_custom_provider_credential() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        assert!(turn_has_credential(
            false,
            false,
            &dirs.paths(),
            dirs.codeness.path(),
            true
        ));
    }

    /// "Before any request": neither the refusal nor the acceptance decision
    /// may touch the network. The listener stands in for the provider; an
    /// accepted connection means the gate leaked a request.
    #[test]
    fn turn_gate_decision_opens_no_socket() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let old_node = env::var_os("NODE_ENV");
        let old_ci = env::var_os("CI");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        unsafe {
            env::remove_var("NODE_ENV");
            env::remove_var("CI");
            env::set_var("ANTHROPIC_BASE_URL", format!("http://{addr}"));
        }
        let refused = turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
        unsafe { env::set_var("ANTHROPIC_API_KEY", "sk-ant-fake") };
        let accepted =
            turn_has_credential(false, false, &dirs.paths(), dirs.codeness.path(), false);
        std::thread::sleep(std::time::Duration::from_millis(100));
        let connected = listener.accept();
        restore_env("NODE_ENV", old_node);
        restore_env("CI", old_ci);
        assert!(!refused, "no credential must refuse the turn");
        assert!(accepted, "an env key must authorize the turn");
        assert!(
            connected.is_err(),
            "the gate must not connect to the provider"
        );
    }

    #[test]
    fn normalize_api_key_token_is_the_last_twenty_characters() {
        // authPortable.ts:17-19 (`apiKey.slice(-20)`), the approval-list token
        // shape.
        // "0123456789abcdefghij" (20) + "KLMO" (4) = 24 chars; slice(-20) drops
        // the leading 4 characters, leaving the last 20.
        let key = "0123456789abcdefghijKLMO";
        assert_eq!(normalize_api_key_for_config(key), "456789abcdefghijKLMO");
        assert_eq!(normalize_api_key_for_config("short"), "short");
    }

    #[test]
    fn aws_sts_output_typeguard_matches_legacy() {
        let valid = serde_json::json!({
            "Credentials": {
                "AccessKeyId": "AKIAEXAMPLE",
                "SecretAccessKey": "secret",
                "SessionToken": "token",
                "Expiration": "2026-01-01T00:00:00Z"
            }
        });
        assert!(is_valid_aws_sts_output(&valid));
        let without_expiration = serde_json::json!({
            "Credentials": {
                "AccessKeyId": "AKIAEXAMPLE",
                "SecretAccessKey": "secret",
                "SessionToken": "token"
            }
        });
        assert!(
            is_valid_aws_sts_output(&without_expiration),
            "Expiration is optional in aws.ts"
        );
        for invalid in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"Credentials": "not-an-object"}),
            serde_json::json!({"Credentials": {"AccessKeyId": "", "SecretAccessKey": "s", "SessionToken": "t"}}),
            serde_json::json!({"Credentials": {"AccessKeyId": "a", "SecretAccessKey": 7, "SessionToken": "t"}}),
            serde_json::json!({"Credentials": {"AccessKeyId": "a", "SecretAccessKey": "s"}}),
        ] {
            assert!(
                !is_valid_aws_sts_output(&invalid),
                "{invalid} must not pass the STS output typeguard"
            );
        }
    }

    #[test]
    fn aws_credentials_provider_error_is_name_based() {
        assert!(is_aws_credentials_provider_error(
            "CredentialsProviderError"
        ));
        assert!(!is_aws_credentials_provider_error("UnknownError"));
        assert!(!is_aws_credentials_provider_error(""));
    }

    #[test]
    fn aws_auth_status_manager_matches_legacy_transitions() {
        let mut manager = AwsAuthStatusManager::new();
        assert_eq!(manager.get_status(), AwsAuthStatus::default());

        manager.start_authentication();
        manager.add_output("Opening browser");
        manager.add_output("Waiting for confirmation");
        assert_eq!(
            manager.get_status(),
            AwsAuthStatus {
                is_authenticating: true,
                output: vec![
                    "Opening browser".to_owned(),
                    "Waiting for confirmation".to_owned()
                ],
                error: None,
            }
        );

        manager.end_authentication(true);
        assert_eq!(
            manager.get_status(),
            AwsAuthStatus::default(),
            "success clears the status completely"
        );

        manager.start_authentication();
        manager.add_output("failed line");
        manager.set_error("no credentials");
        manager.end_authentication(false);
        let failed = manager.get_status();
        assert!(!failed.is_authenticating);
        assert_eq!(failed.output, vec!["failed line".to_owned()]);
        assert_eq!(failed.error.as_deref(), Some("no credentials"));

        manager.start_authentication();
        assert_eq!(
            manager.get_status(),
            AwsAuthStatus {
                is_authenticating: true,
                output: Vec::new(),
                error: None
            },
            "a new attempt clears the previous output and error"
        );
    }

    #[test]
    fn custom_store_selection_falls_back_to_first_provider() {
        // customApiStorage.ts:44-46 — a currentProviderId that matches nothing
        // still resolves to the first valid provider entry.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        dirs.with_credentials(
            r#"{"customApiEndpoint":{"currentProviderId":"absent","providers":[
                {"id":"x","apiKey":"first-provider-key"},{"id":"y"}
            ]}}"#,
        );
        let key = custom_api_key_from_store(dirs.legacy.path());
        assert_eq!(key.as_deref(), Some("first-provider-key"));
    }

    #[test]
    fn oauth_config_file_suffix_mirrors_legacy_constants() {
        // env.ts:28-33 + oauth.ts:6-31 — the suffixed global config file name
        // only when CLAUDE_CONFIG_DIR is set and a suffix applies.
        let _guard = env_guard();
        let _scrub = scrub_env();
        assert_eq!(oauth_config_file_suffix(), "");
        unsafe {
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://custom.example.test",
            )
        };
        assert_eq!(oauth_config_file_suffix(), "-custom-oauth");
        unsafe { env::remove_var("CLAUDE_CODE_CUSTOM_OAUTH_URL") };
        unsafe {
            env::set_var("USER_TYPE", "ant");
            env::set_var("USE_STAGING_OAUTH", "1");
        };
        assert_eq!(oauth_config_file_suffix(), "-staging-oauth");
    }

    #[test]
    fn legacy_global_config_file_prefers_the_dot_config_json_fallback() {
        // env.ts:20-26 — when {home}/.config.json exists it wins over
        // {home}/.claude.json regardless of other state.
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        dirs.with_legacy_global("{}");
        assert_eq!(
            dirs.paths().legacy_global_config_file(),
            dirs.legacy.path().join(".claude.json")
        );
        fs::write(dirs.legacy.path().join(".config.json"), "{}").unwrap();
        assert_eq!(
            dirs.paths().legacy_global_config_file(),
            dirs.legacy.path().join(".config.json")
        );
    }

    /// The full `getGlobalClaudeFile` ladder (`src/utils/env.ts:19-33`) as a
    /// table, including the two legs the old copy was missing: the OAuth suffix
    /// and the `getDogeGlobalConfigFile` default.
    ///
    /// `CLAUDE_CONFIG_DIR` is always pinned to the fixture root, which is what
    /// `SettingsPaths::resolve()` would do (`config.rs:2197`), so `legacy_home`
    /// and legacy's `getClaudeConfigHomeDir()` name the same directory. Each row
    /// is (label, `.config.json` present, `CLAUDE_CONFIG_DIR` set, suffix,
    /// expected file name).
    #[test]
    fn legacy_global_config_file_covers_every_leg_of_the_legacy_ladder() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dirs = ProvenanceDirs::new();
        let root = dirs.legacy.path();

        for (label, dot_config, config_dir, suffix, expected) in [
            // leg 1 — `.config.json` wins over everything, even with a suffix.
            (
                "dot-config wins",
                true,
                true,
                "-staging-oauth",
                ".config.json",
            ),
            (
                "dot-config wins without dir",
                true,
                false,
                "",
                ".config.json",
            ),
            // leg 2 — no CLAUDE_CONFIG_DIR: getDogeGlobalConfigFile().
            ("doge default", false, false, "", ".claude.json"),
            // leg 3 — CLAUDE_CONFIG_DIR set: `.claude<suffix>.json`; an empty
            // suffix collapses onto leg 2's name, which is legacy's own
            // behaviour (`getGlobalClaudeFile` reads `.claude.json`).
            (
                "custom oauth",
                false,
                true,
                "-custom-oauth",
                ".claude-custom-oauth.json",
            ),
            (
                "local oauth",
                false,
                true,
                "-local-oauth",
                ".claude-local-oauth.json",
            ),
            (
                "staging oauth",
                false,
                true,
                "-staging-oauth",
                ".claude-staging-oauth.json",
            ),
            ("empty suffix", false, true, "", ".claude.json"),
        ] {
            let dot_config_path = root.join(".config.json");
            let _ = fs::remove_file(&dot_config_path);
            if dot_config {
                fs::write(&dot_config_path, "{}").unwrap();
            }
            match config_dir {
                true => unsafe { env::set_var("CLAUDE_CONFIG_DIR", root) },
                false => unsafe { env::remove_var("CLAUDE_CONFIG_DIR") },
            }
            // Drive the suffix through the variable legacy actually reads, so
            // this exercises `oauth_config_file_suffix` rather than a stub.
            unsafe { env::remove_var("CLAUDE_CODE_CUSTOM_OAUTH_URL") };
            unsafe { env::remove_var("USER_TYPE") };
            unsafe { env::remove_var("USE_LOCAL_OAUTH") };
            unsafe { env::remove_var("USE_STAGING_OAUTH") };
            match suffix {
                "-custom-oauth" => unsafe {
                    env::set_var(
                        "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                        "https://custom.example.test",
                    )
                },
                "-local-oauth" => unsafe {
                    env::set_var("USER_TYPE", "ant");
                    env::set_var("USE_LOCAL_OAUTH", "1");
                },
                "-staging-oauth" => unsafe {
                    env::set_var("USER_TYPE", "ant");
                    env::set_var("USE_STAGING_OAUTH", "1");
                },
                "" => {}
                other => panic!("unknown suffix in fixture: {other}"),
            }
            assert_eq!(
                dirs.paths().legacy_global_config_file(),
                root.join(expected),
                "row: {label}"
            );
        }
    }

    // ---- `RealApiKeyHelperRunner`: the one piece of this port that spawns a
    // process for credentials, previously covered by nothing at all.
    //
    // Every assertion here is about the CHILD HANDLING (which stream is read in
    // what order, whether the deadline actually fires, what a non-zero exit
    // reports), not about credentials, so no test in this block can put a real
    // key on a pipe or in a log.
    //
    // The command is always handed to cmd, so these tests deliberately avoid quoting: the runner passes its single argument to
    // the shell verbatim, and a `\"` inside it arrives at node as two literal
    // characters (`MODULE_NOT_FOUND`), which measures the shell and not the
    // child handling under test. Scripts therefore live at unquoted paths, and a
    // host whose temp dir contains a space skips these rather than mis-testing.

    /// Write `body` as a node script and return the command that runs it.
    ///
    /// The returned `TempDir` must outlive the run — dropping it deletes the
    /// script the child is reading.
    fn node_helper(body: &str) -> Option<(String, tempfile::TempDir)> {
        let dir = tempfile::tempdir().ok()?;
        // A space here would force quoting, which the shell cannot round-trip
        // through this seam (see the block comment above).
        if dir.path().to_string_lossy().contains(' ') {
            return None;
        }
        let script = dir.path().join("helper.js");
        fs::write(&script, body).ok()?;
        Some((format!("node {}", script.display()), dir))
    }

    /// `false` when node is absent, so the process-volume tests skip instead of
    /// failing for a reason unrelated to the code under test.
    fn node_available() -> bool {
        let probe = std::process::Command::new("cmd")
            .args(["/C", "node", "--version"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        matches!(probe, Ok(ref s) if s.success())
    }

    #[test]
    fn helper_runner_returns_stdout_and_reports_success_for_a_clean_exit() {
        let Some((command, _guard)) = node_available()
            .then(|| node_helper("process.stdout.write('helper-value')"))
            .flatten()
        else {
            return;
        };
        let run = RealApiKeyHelperRunner.run(&command, API_KEY_HELPER_TIMEOUT_MS);
        assert!(!run.failed, "clean exit must not be failed: {run:?}");
        assert!(!run.timed_out);
        assert_eq!(run.exit_code, Some(0));
        assert_eq!(run.stdout, "helper-value");
        assert!(run.spawn_error.is_none(), "{:?}", run.spawn_error);
    }

    #[test]
    fn helper_runner_marks_a_nonzero_exit_failed_and_keeps_stderr() {
        let Some((command, _guard)) = node_available()
            .then(|| node_helper("process.stderr.write('helper-wrote-to-stderr');process.exit(3)"))
            .flatten()
        else {
            return;
        };
        let run = RealApiKeyHelperRunner.run(&command, API_KEY_HELPER_TIMEOUT_MS);
        assert!(run.failed, "exit 3 must be failed");
        assert_eq!(run.exit_code, Some(3));
        assert!(!run.timed_out, "a deliberate exit is not a timeout");
        assert_eq!(run.stderr, "helper-wrote-to-stderr");
    }

    /// A command the shell cannot run still has to come back as a described
    /// failure. Note what this CANNOT prove: because the runner always wraps in
    /// `cmd`/`sh`, the shell itself starts successfully, so `spawn_error` stays
    /// `None` and the failure surfaces as the shell's own non-zero exit. A real
    /// spawn error needs the shell binary itself to be missing, which no test in
    /// a suite that shells out can provoke — recorded rather than papered over
    /// with a tautological assertion.
    #[test]
    fn helper_runner_reports_a_failing_command_without_panicking() {
        let run = RealApiKeyHelperRunner.run(
            "this-program-does-not-exist-anywhere-9f3c2a",
            API_KEY_HELPER_TIMEOUT_MS,
        );
        assert!(run.failed, "an unrunnable command must be failed: {run:?}");
        assert!(run.stdout.is_empty(), "{:?}", run.stdout);
        assert!(
            !run.timed_out,
            "a missing program must not be reported as a deadline: {run:?}"
        );
    }

    #[test]
    fn helper_runner_kills_a_hanging_helper_at_the_deadline() {
        let Some((command, _guard)) = node_available()
            .then(|| node_helper("setTimeout(()=>{},1000000)"))
            .flatten()
        else {
            return;
        };
        let started = std::time::Instant::now();
        // Writes nothing and never exits — the exact shape `Child::wait()` with
        // no deadline would hang the whole CLI on.
        let run = RealApiKeyHelperRunner.run(&command, 1_500);
        let elapsed = started.elapsed();
        assert!(run.timed_out, "the deadline must be reported: {run:?}");
        assert!(run.failed);
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "the watchdog must not wait for the child's own lifetime: {elapsed:?}"
        );
    }

    /// The drain-order regression guard.
    ///
    /// Reading stdout to EOF BEFORE touching stderr deadlocks once the helper
    /// writes more to stderr than the OS pipe buffer holds: the child blocks
    /// writing stderr, so it never exits, so stdout never reaches EOF. A body
    /// that clears that buffer is what makes this test prove the ordering; the
    /// generous deadline keeps a regression a bounded red rather than a hang.
    #[test]
    fn helper_runner_drains_a_large_stderr_without_deadlocking() {
        let Some((command, _guard)) = node_available()
            .then(|| {
                node_helper(
                    "process.stderr.write('e'.repeat(200000));process.stdout.write('after')",
                )
            })
            .flatten()
        else {
            return;
        };
        // 200 KB to stderr, THEN a stdout write, then exit: under a sequential
        // stdout-first drain the stdout write is never reached.
        let run = RealApiKeyHelperRunner.run(&command, 20_000);
        assert_eq!(
            run.stdout, "after",
            "stdout must survive a large stderr (sequential drain deadlocks); timed_out={}",
            run.timed_out
        );
        assert_eq!(run.stderr.chars().count(), 200_000);
        assert!(!run.timed_out);
        assert!(!run.failed);
    }
    // -----------------------------------------------------------------------
    // Manual authorization-code exchange (the Console dialog's paste field)
    // -----------------------------------------------------------------------

    /// A [`TokenTransport`] that answers from a fixture and records every
    /// request it was handed. The paste exchange is asserted through this, so no
    /// test in this block opens a listener or resolves a host: the URL it is
    /// given is data and is never dialled.
    struct ScriptedTransport {
        reply: std::result::Result<TokenEndpointReply, String>,
        seen: Mutex<Vec<TokenRequest>>,
    }

    impl ScriptedTransport {
        fn replying(reply: TokenEndpointReply) -> Self {
            Self {
                reply: Ok(reply),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                reply: Err(message.to_owned()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> Vec<TokenRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl TokenTransport for ScriptedTransport {
        fn post_json(&self, request: &TokenRequest) -> Result<TokenEndpointReply> {
            self.seen.lock().unwrap().push(request.clone());
            match &self.reply {
                Ok(reply) => Ok(reply.clone()),
                Err(message) => Err(anyhow::anyhow!("{message}")),
            }
        }
    }

    /// The token URL the paste seam resolves. `https://` only because
    /// `validate_oauth_endpoint` demands it for a non-loopback host, and a
    /// scripted transport means nothing ever connects to this name. Pinned
    /// rather than defaulted so the test asserts the URL the seam resolved.
    const PINNED_TOKEN_URL: &str = "https://oauth.example.test/v1/oauth/token";

    /// A pending login as the console driver would hold one. The redirect is
    /// legacy's paste redirect ([`MANUAL_REDIRECT_URL`]): `SubmitManualCode` only
    /// exists on the manual path, whose authorize URL carries exactly that.
    fn pending_paste_login(expires_in_secs: Option<u64>) -> PendingOAuthLogin {
        PendingOAuthLogin::generate(MANUAL_REDIRECT_URL.to_owned(), expires_in_secs)
            .expect("PKCE material")
    }

    /// One JSON token response, the shape `exchangeCodeForTokens` reads.
    fn token_reply(status: u16, status_text: &str, body: serde_json::Value) -> TokenEndpointReply {
        TokenEndpointReply {
            status,
            status_text: status_text.to_owned(),
            body,
        }
    }

    /// The success half: legacy's body, sent once, in legacy's field order
    /// (`src/services/oauth/client.ts:115-133`), producing the credential
    /// `formatTokens` would build (`src/services/oauth/index.ts:169-191`).
    ///
    /// The serialised body — not merely its key set — is asserted on purpose:
    /// this crate compiles `serde_json` with `preserve_order` (`Cargo.toml:40-42`),
    /// so a reordered field is a real divergence from what legacy puts on the
    /// wire, and `expires_in` must be absent when the flow did not ask for it.
    #[test]
    fn manual_code_exchange_posts_legacy_body_and_returns_the_credential() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()` and restored by `scrub_env()`'s
        // drop, which holds the host value for this process.
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL) };
        let pending = pending_paste_login(None);
        let transport = ScriptedTransport::replying(token_reply(
            200,
            "OK",
            serde_json::json!({
                "access_token": "manual-access",
                "refresh_token": "manual-refresh",
                "expires_in": 3600_u64,
                "scope": "user:profile user:inference",
            }),
        ));

        let outcome =
            submit_manual_authorization_code("pasted-code", &pending.state, &pending, &transport);

        let ManualExchangeOutcome::Succeeded(credential) = outcome else {
            panic!("a 200 token response must succeed, got {outcome:?}");
        };
        assert_eq!(credential.access_token, "manual-access");
        assert_eq!(credential.refresh_token.as_deref(), Some("manual-refresh"));
        assert_eq!(credential.scopes, vec!["user:profile", "user:inference"]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            credential.expires_at.is_some_and(|at| at >= now + 3599),
            "expires_at must be now + expires_in: {credential:?}"
        );

        let seen = transport.seen();
        assert_eq!(seen.len(), 1, "exactly one token POST: {seen:?}");
        assert_eq!(seen[0].url, PINNED_TOKEN_URL);
        assert_eq!(
            seen[0].content_type, "application/json",
            "legacy sends headers: {{'Content-Type': 'application/json'}} (client.ts:131)"
        );
        assert_eq!(
            serde_json::to_string(&seen[0].body).unwrap(),
            format!(
                "{{\"grant_type\":\"authorization_code\",\"code\":\"pasted-code\",\"redirect_uri\":\"{MANUAL_REDIRECT_URL}\",\"client_id\":\"{DEFAULT_OAUTH_CLIENT_ID}\",\"code_verifier\":\"{}\",\"state\":\"{}\"}}",
                pending.verifier, pending.state
            ),
            "legacy's body, in legacy's order, with no `expires_in` when none was requested"
        );
    }

    /// `setup-token`'s `expiresIn` reaches the body as the snake_case
    /// `expires_in` appended after the six fixed fields
    /// (`src/services/oauth/client.ts:126-127`) — never a camelCase key.
    #[test]
    fn manual_code_exchange_appends_expires_in_only_when_requested() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()`; restored by `scrub_env`.
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL) };
        let pending = pending_paste_login(Some(SETUP_TOKEN_EXPIRES_IN_SECS));
        let transport = ScriptedTransport::replying(token_reply(
            200,
            "OK",
            serde_json::json!({"access_token": "manual-access"}),
        ));

        let outcome =
            submit_manual_authorization_code("pasted-code", &pending.state, &pending, &transport);

        assert!(
            matches!(outcome, ManualExchangeOutcome::Succeeded(_)),
            "got {outcome:?}"
        );
        let seen = transport.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            serde_json::to_string(&seen[0].body).unwrap(),
            format!(
                "{{\"grant_type\":\"authorization_code\",\"code\":\"pasted-code\",\"redirect_uri\":\"{MANUAL_REDIRECT_URL}\",\"client_id\":\"{DEFAULT_OAUTH_CLIENT_ID}\",\"code_verifier\":\"{}\",\"state\":\"{}\",\"expires_in\":{SETUP_TOKEN_EXPIRES_IN_SECS}}}",
                pending.verifier, pending.state
            )
        );
    }

    /// Legacy's two non-200 sentences
    /// (`src/services/oauth/client.ts:135-141`), before
    /// `ConsoleOAuthFlow.tsx:364-384` maps them (`Token exchange failed` → the
    /// retry sentence, any other text passed through unchanged). See
    /// [`code_exchange_outcome`] for what today's axios call path shows instead.
    #[test]
    fn manual_code_exchange_reports_invalid_grant_like_legacy() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()`; restored by `scrub_env`.
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL) };
        let pending = pending_paste_login(None);

        let rejected = ScriptedTransport::replying(token_reply(
            400,
            "Bad Request",
            serde_json::json!({
                "error": "invalid_grant",
                "error_description": "authorization code not found or already used",
            }),
        ));
        assert_eq!(
            submit_manual_authorization_code("stale-code", &pending.state, &pending, &rejected),
            ManualExchangeOutcome::Failed {
                message: "Token exchange failed (400): Bad Request".to_owned()
            },
            "legacy interpolates status and its reason phrase, not the body"
        );
        assert_eq!(
            rejected.seen().len(),
            1,
            "a rejected code is sent before the server can reject it"
        );

        let unauthorized = ScriptedTransport::replying(token_reply(
            401,
            "Unauthorized",
            serde_json::json!({"error": "invalid_grant"}),
        ));
        assert_eq!(
            submit_manual_authorization_code("bad-code", &pending.state, &pending, &unauthorized),
            ManualExchangeOutcome::Failed {
                message: "Authentication failed: Invalid authorization code".to_owned()
            },
            "401 has its own sentence in legacy"
        );
    }

    /// A transport failure must surface as legacy's error text, not a panic and
    /// not a `Result` the driver would have to unwrap.
    #[test]
    fn manual_code_exchange_reports_a_transport_failure() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()`; restored by `scrub_env`.
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL) };
        let pending = pending_paste_login(None);
        let transport = ScriptedTransport::failing("connect ECONNREFUSED 127.0.0.1:9");

        assert_eq!(
            submit_manual_authorization_code("pasted-code", &pending.state, &pending, &transport),
            ManualExchangeOutcome::Failed {
                message: "OAuth token request failed: connect ECONNREFUSED 127.0.0.1:9".to_owned()
            }
        );
        assert_eq!(
            transport.seen().len(),
            1,
            "the failing request was attempted"
        );
    }

    /// The one check the paste seam performs *before* the network: a stale or
    /// stolen `code#state` never reaches the token endpoint, and its message is
    /// the one the terminal paste path already prints.
    #[test]
    fn manual_code_exchange_rejects_a_state_mismatch_before_any_request() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()`; restored by `scrub_env`.
        unsafe { env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL) };
        let pending = pending_paste_login(None);
        let transport = ScriptedTransport::replying(token_reply(
            200,
            "OK",
            serde_json::json!({"access_token": "must-not-be-minted"}),
        ));

        assert_eq!(
            submit_manual_authorization_code(
                "pasted-code",
                "not-the-pending-state",
                &pending,
                &transport
            ),
            ManualExchangeOutcome::Failed {
                message: MANUAL_CODE_STATE_ERROR.to_owned()
            }
        );
        assert_eq!(
            submit_manual_authorization_code("", &pending.state, &pending, &transport),
            ManualExchangeOutcome::Failed {
                message: MANUAL_CODE_FORM_ERROR.to_owned()
            }
        );
        assert!(
            transport.seen().is_empty(),
            "a rejected paste must never reach the token endpoint"
        );
    }

    /// The `CLAUDE_CODE_CUSTOM_OAUTH_URL` gate is a property of the config read
    /// (`configured_token_url`), so it fails this leg too rather than letting an
    /// unapproved base through a pinned `CLAUDE_CODE_OAUTH_TOKEN_URL`.
    #[test]
    fn manual_code_exchange_blocks_an_unapproved_custom_base() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let root = tempfile::tempdir().unwrap();
        let (_legacy, _codeness) = isolated_oauth_env(root.path());
        // SAFETY: serialized by `env_guard()`; restored by `scrub_env`.
        unsafe {
            env::set_var("CLAUDE_CODE_OAUTH_TOKEN_URL", PINNED_TOKEN_URL);
            env::set_var(
                "CLAUDE_CODE_CUSTOM_OAUTH_URL",
                "https://claude.fedstart.com.evil.test",
            );
        }
        let pending = pending_paste_login(None);
        let transport = ScriptedTransport::replying(token_reply(
            200,
            "OK",
            serde_json::json!({"access_token": "must-not-be-minted"}),
        ));

        assert_eq!(
            submit_manual_authorization_code("pasted-code", &pending.state, &pending, &transport),
            ManualExchangeOutcome::Failed {
                message: "CLAUDE_CODE_CUSTOM_OAUTH_URL is not an approved endpoint.".to_owned()
            }
        );
        assert!(transport.seen().is_empty(), "nothing may be sent");
    }

    #[test]
    fn bounded_json_reader_rejects_oversized_content_length_and_body() {
        let body = vec![b'x'; 8];
        assert!(
            read_limited_body(std::io::Cursor::new(body.clone()), Some(9), 8, "fixture").is_err()
        );
        assert!(read_limited_body(std::io::Cursor::new(body), None, 7, "fixture").is_err());
        assert_eq!(
            read_limited_body(std::io::Cursor::new(vec![b'x'; 8]), Some(8), 8, "fixture")
                .unwrap()
                .len(),
            8
        );
    }

    #[test]
    fn token_response_parser_rejects_malformed_or_oversized_values() {
        assert!(
            stored_oauth_from_token_response(&serde_json::json!({}), None, "user:inference")
                .unwrap_err()
                .to_string()
                .contains("access_token")
        );
        assert!(
            stored_oauth_from_token_response(
                &serde_json::json!({"access_token": "line\nbreak"}),
                None,
                "user:inference",
            )
            .is_err()
        );
        assert!(
            stored_oauth_from_token_response(
                &serde_json::json!({
                    "access_token": "x".repeat(MAX_OAUTH_TOKEN_BYTES + 1),
                }),
                None,
                "user:inference",
            )
            .is_err()
        );
        assert!(
            stored_oauth_from_token_response(
                &serde_json::json!({
                    "access_token": "token",
                    "expires_in": "tomorrow",
                }),
                None,
                "user:inference",
            )
            .is_err()
        );
        assert!(
            stored_oauth_from_token_response(
                &serde_json::json!({
                    "access_token": "token",
                    "expires_in": MAX_OAUTH_EXPIRES_IN_SECS + 1,
                }),
                None,
                "user:inference",
            )
            .is_err()
        );
    }

    #[test]
    fn token_response_parser_preserves_the_previous_refresh_token() {
        let parsed = stored_oauth_from_token_response(
            &serde_json::json!({"access_token": "fresh"}),
            Some("old-refresh"),
            "user:inference",
        )
        .unwrap();
        assert_eq!(parsed.refresh_token.as_deref(), Some("old-refresh"));
        assert_eq!(parsed.scopes, vec!["user:inference"]);
    }

    #[test]
    fn token_endpoint_debug_never_prints_credential_material() {
        let reply = TokenEndpointReply {
            status: 200,
            status_text: "OK".to_owned(),
            body: serde_json::json!({
                "access_token": "access-debug-secret",
                "refresh_token": "refresh-debug-secret",
            }),
        };
        let text = format!("{reply:?}");
        assert!(!text.contains("access-debug-secret"), "{text}");
        assert!(!text.contains("refresh-debug-secret"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }

    #[test]
    fn oversized_or_corrupt_stored_oauth_is_not_logged_in() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("oauth.json"),
            vec![b'x'; MAX_STORED_OAUTH_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_stored_oauth(dir.path()).is_err());
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(!status.logged_in);
        assert!(!status.persistent_credentials);

        fs::write(dir.path().join("oauth.json"), "{not-json").unwrap();
        assert!(read_stored_oauth(dir.path()).is_err());
        let status = with_config_dir(dir.path(), inspect).unwrap();
        assert!(!status.logged_in);
        assert_eq!(status.auth_method, "none");
    }

    #[test]
    fn ci_oauth_selection_refuses_expired_or_non_inference_records() {
        let _guard = env_guard();
        let _scrub = scrub_env();
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("oauth.json"),
            serde_json::json!({
                "access_token": "ci-token",
                "refresh_token": "refresh",
                "expires_at": 1,
                "scopes": ["user:inference"],
            })
            .to_string(),
        )
        .unwrap();
        assert!(claude_oauth_token_for_ci(dir.path()).is_err());

        fs::write(
            dir.path().join("oauth.json"),
            serde_json::json!({
                "access_token": "ci-token",
                "refresh_token": "refresh",
                "scopes": ["org:create_api_key"],
            })
            .to_string(),
        )
        .unwrap();
        assert!(claude_oauth_token_for_ci(dir.path()).is_err());
    }

    #[test]
    fn adoption_never_returns_an_expired_different_token() {
        let record = StoredOAuth {
            access_token: "stored-expired".to_owned(),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some(1),
            scopes: vec![CLAUDE_AI_INFERENCE_SCOPE.to_owned()],
            subscription_type: None,
            rate_limit_tier: None,
            account: None,
        };
        assert!(adoptable_credential(&record, "failed-token").is_none());
    }
}
