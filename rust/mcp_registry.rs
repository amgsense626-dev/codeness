//! Port of `src/services/mcp/officialRegistry.ts`.
//!
//! Legacy keeps one module-global `Set<string>` of normalized official MCP
//! server URLs. A fire-and-forget fetch at startup fills it, and the analytics
//! metadata gate (`src/services/analytics/metadata.ts:112`) reads it to decide
//! whether an MCP base URL may be logged verbatim. The lookup is fail-closed:
//! before the fetch lands, and after it fails, every URL is non-official.
//!
//! The registry request is the one place legacy hard-codes
//! `api.anthropic.com`; there is no base-URL override, so this port keeps the
//! same constant rather than routing through a provider-aware client.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// `https://api.anthropic.com/mcp-registry/v0/servers?version=latest&visibility=commercial`
/// (`officialRegistry.ts:40`). The query is part of the request, not a filter
/// applied locally: the registry returns only commercial-visibility servers.
pub const OFFICIAL_MCP_REGISTRY_URL: &str =
    "https://api.anthropic.com/mcp-registry/v0/servers?version=latest&visibility=commercial";

/// `axios.get(..., { timeout: 5000 })` (`officialRegistry.ts:41`). The timeout
/// covers the whole request, matching axios's `timeout` option.
pub const OFFICIAL_MCP_REGISTRY_TIMEOUT: Duration = Duration::from_secs(5);

/// `RegistryResponse` (`officialRegistry.ts:11-13`).
#[derive(Deserialize)]
struct RegistryResponse {
    servers: Vec<RegistryEntry>,
}

/// `RegistryServer` (`officialRegistry.ts:5-9`). `server` is required: legacy
/// dereferences `entry.server.remotes`, so a missing `server` is a parse-time
/// failure that the surrounding `catch` logs and swallows.
#[derive(Deserialize)]
struct RegistryEntry {
    server: RegistryServer,
}

#[derive(Deserialize)]
struct RegistryServer {
    /// `remotes?: Array<{ url: string }>` — legacy's `?? []` also covers an
    /// explicit `null`, so both missing and null collapse to an empty list.
    #[serde(default)]
    remotes: Option<Vec<RegistryRemote>>,
}

#[derive(Deserialize)]
struct RegistryRemote {
    /// Kept as `Value` so a non-string (or missing) URL is skipped without
    /// failing the whole registry document, which is what legacy's
    /// `new URL(...)` try/catch does.
    #[serde(default)]
    url: serde_json::Value,
}

/// `let officialUrls: Set<string> | undefined` (`officialRegistry.ts:17`).
/// `None` is legacy's `undefined`: fail-closed until a successful fetch.
static OFFICIAL_URLS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn lock_urls() -> MutexGuard<'static, Option<HashSet<String>>> {
    OFFICIAL_URLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `normalizeUrl` (`officialRegistry.ts:19-27`): parse as an absolute URL,
/// drop the query string, then drop **one** trailing slash.
///
/// The result matches what `getLoggingSafeMcpBaseUrl` produces, so a direct
/// set-membership check stands in for legacy's `Set.has()`.
pub fn normalize_url(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    parsed.set_query(None);
    let normalized = parsed.to_string();
    Some(
        normalized
            .strip_suffix('/')
            .unwrap_or(&normalized)
            .to_owned(),
    )
}

/// The body half of [`prefetch_official_mcp_urls`]: parse
/// `{servers:[{server:{remotes:[{url}]}}]}` into the normalized URL set.
fn parse_registry_urls(body: &str) -> Result<HashSet<String>> {
    let document: RegistryResponse = serde_json::from_str(body)
        .context("MCP registry response was not the expected JSON shape")?;
    let mut urls = HashSet::new();
    for entry in document.servers {
        for remote in entry.server.remotes.unwrap_or_default() {
            let Some(url) = remote.url.as_str() else {
                continue;
            };
            if let Some(normalized) = normalize_url(url) {
                urls.insert(normalized);
            }
        }
    }
    Ok(urls)
}

const MAX_MCP_REGISTRY_BODY_BYTES: usize = 4 * 1024 * 1024;

/// The network half. `reqwest::blocking` matches the MCP remote client in
/// `mcp.rs`, and the builder timeout is the axios 5 s bound.
fn fetch_registry_body(url: &str) -> Result<String> {
    use std::io::Read as _;

    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(OFFICIAL_MCP_REGISTRY_TIMEOUT)
        .timeout(OFFICIAL_MCP_REGISTRY_TIMEOUT)
        .build()
        .context("could not create the MCP registry HTTP client")?;
    let response = client
        .get(url)
        .send()
        .context("MCP registry request failed")?;
    let status = response.status();
    if !status.is_success() {
        // axios rejects non-2xx by default; the caller logs and keeps the
        // previous (or `None`) set.
        bail!("MCP registry request failed with status {status}");
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MCP_REGISTRY_BODY_BYTES as u64)
    {
        bail!("MCP registry response body exceeds {MAX_MCP_REGISTRY_BODY_BYTES} bytes");
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_MCP_REGISTRY_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("MCP registry response body was unreadable")?;
    if bytes.len() > MAX_MCP_REGISTRY_BODY_BYTES {
        bail!("MCP registry response body exceeds {MAX_MCP_REGISTRY_BODY_BYTES} bytes");
    }
    String::from_utf8(bytes).context("MCP registry response body was not valid UTF-8")
}

/// Fire-and-forget fetch of the official MCP registry
/// (`prefetchOfficialMcpUrls`, `officialRegistry.ts:33-60`).
///
/// Failures are logged and swallowed: a registry outage must never fail a
/// session. On success the previous set is replaced wholesale, exactly as
/// legacy assigns `officialUrls = urls`.
pub fn prefetch_official_mcp_urls() {
    prefetch_with(|name| std::env::var(name).ok(), fetch_registry_body);
}

/// The testable core. The env lookup is injected so the skip gate can be
/// exercised without touching process globals, and the fetch is a parameter
/// so tests never reach the network.
fn prefetch_with(env: impl Fn(&str) -> Option<String>, fetch: impl FnOnce(&str) -> Result<String>) {
    // Legacy's bare `if (process.env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC)
    // return` — presence, not truthiness (`"0"` still skips). The analytics
    // gate carries that exact rule.
    if crate::analytics::is_essential_traffic_only(&env) {
        return;
    }
    match fetch(OFFICIAL_MCP_REGISTRY_URL).and_then(|body| parse_registry_urls(&body)) {
        Ok(urls) => {
            crate::log_debug(&format!(
                "[mcp-registry] Loaded {} official MCP URLs",
                urls.len()
            ));
            *lock_urls() = Some(urls);
        }
        Err(error) => {
            crate::log_debug(&format!("Failed to fetch MCP registry: {error:#}"));
        }
    }
}

/// `isOfficialMcpUrl` (`officialRegistry.ts:66-68`): true only for a
/// normalized URL that a successful fetch put in the set. An undefined
/// registry (never fetched, fetch failed, or reset) is `false`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_official_mcp_url(normalized_url: &str) -> bool {
    lock_urls()
        .as_ref()
        .is_some_and(|urls| urls.contains(normalized_url))
}
