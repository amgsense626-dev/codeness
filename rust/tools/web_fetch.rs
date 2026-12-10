//! WebFetch: fetch a URL, convert HTML to Markdown, and answer a prompt about
//! the content.
//!
//! Ported from `src/tools/WebFetchTool/{WebFetchTool,utils,preapproved}.ts`.
//! The model-backed prompt-application step is behind the [`PromptProcessor`]
//! trait: the legacy tool calls a small fast model, which this crate cannot do
//! from the tool layer, so callers install a processor through
//! [`super::LocalTools::set_prompt_processor`]. Without one the fetched
//! Markdown is returned verbatim (the same shape the legacy code produces for
//! preapproved `text/markdown` responses).
use super::html::html_to_markdown;
use super::workspace::Workspace;
use anyhow::{Context, Result, bail};
use reqwest::{Url, blocking::Client};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const WEB_FETCH_TOOL_NAME: &str = "WebFetch";

const MAX_URL_LENGTH: usize = 2000;
const MAX_HTTP_CONTENT_LENGTH: usize = 10 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const DOMAIN_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 10;
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_CACHE_BYTES: usize = 50 * 1024 * 1024;
/// Byte accounting alone lets many tiny responses retain full URLs and
/// per-entry overhead; cap the entry count too.
const MAX_CACHE_ENTRIES: usize = 512;
pub const MAX_MARKDOWN_LENGTH: usize = 100_000;

/// HTML larger than this is truncated before parsing so a hostile or
/// pathological page cannot force unbounded allocation in the converter.
const MAX_HTML_CONVERSION_BYTES: usize = 8 * 1024 * 1024;
/// The domain preflight reply is a tiny JSON document; cap it so a broken
/// endpoint cannot stream an unbounded body into memory.
const MAX_DOMAIN_CHECK_BYTES: usize = 64 * 1024;

/// Legacy `DOMAIN_CHECK_CACHE` (`utils.ts:75`): hostname-keyed, 5-minute TTL
/// (shorter than the URL cache) and 128 entries.
const DOMAIN_CHECK_TTL: Duration = Duration::from_secs(5 * 60);
const DOMAIN_CHECK_CACHE_MAX: usize = 128;

/// Hostnames (or hostname + path prefixes) WebFetch may read without a rule.
const PREAPPROVED_HOSTS: &[&str] = &[
    "platform.claude.com",
    "code.claude.com",
    "modelcontextprotocol.io",
    "github.com/anthropics",
    "agentskills.io",
    "docs.python.org",
    "en.cppreference.com",
    "docs.oracle.com",
    "learn.microsoft.com",
    "developer.mozilla.org",
    "go.dev",
    "pkg.go.dev",
    "www.php.net",
    "docs.swift.org",
    "kotlinlang.org",
    "ruby-doc.org",
    "doc.rust-lang.org",
    "www.typescriptlang.org",
    "react.dev",
    "angular.io",
    "vuejs.org",
    "nextjs.org",
    "expressjs.com",
    "nodejs.org",
    "bun.sh",
    "jquery.com",
    "getbootstrap.com",
    "tailwindcss.com",
    "d3js.org",
    "threejs.org",
    "redux.js.org",
    "webpack.js.org",
    "jestjs.io",
    "reactrouter.com",
    "docs.djangoproject.com",
    "flask.palletsprojects.com",
    "fastapi.tiangolo.com",
    "pandas.pydata.org",
    "numpy.org",
    "www.tensorflow.org",
    "pytorch.org",
    "scikit-learn.org",
    "matplotlib.org",
    "requests.readthedocs.io",
    "jupyter.org",
    "laravel.com",
    "symfony.com",
    "wordpress.org",
    "docs.spring.io",
    "hibernate.org",
    "tomcat.apache.org",
    "gradle.org",
    "maven.apache.org",
    "asp.net",
    "dotnet.microsoft.com",
    "nuget.org",
    "blazor.net",
    "reactnative.dev",
    "docs.flutter.dev",
    "developer.apple.com",
    "developer.android.com",
    "keras.io",
    "spark.apache.org",
    "huggingface.co",
    "www.kaggle.com",
    "www.mongodb.com",
    "redis.io",
    "www.postgresql.org",
    "dev.mysql.com",
    "www.sqlite.org",
    "graphql.org",
    "prisma.io",
    "docs.aws.amazon.com",
    "cloud.google.com",
    "kubernetes.io",
    "www.docker.com",
    "www.terraform.io",
    "www.ansible.com",
    "vercel.com/docs",
    "docs.netlify.com",
    "devcenter.heroku.com",
    "cypress.io",
    "selenium.dev",
    "docs.unity.com",
    "docs.unrealengine.com",
    "git-scm.com",
    "nginx.org",
    "httpd.apache.org",
];

/// `isPreapprovedHost` from `preapproved.ts`: hostname-only entries match
/// exactly; path-scoped entries require a path segment boundary so that
/// `/anthropics` cannot match `/anthropics-evil`.
pub fn is_preapproved_host(hostname: &str, pathname: &str) -> bool {
    for entry in PREAPPROVED_HOSTS {
        match entry.split_once('/') {
            None => {
                if *entry == hostname {
                    return true;
                }
            }
            Some((host, path)) => {
                if host != hostname {
                    continue;
                }
                let prefix = format!("/{path}");
                if pathname == prefix || pathname.starts_with(&format!("{prefix}/")) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_preapproved_url(url: &str) -> bool {
    match Url::parse(url) {
        Ok(parsed) => is_preapproved_host(parsed.host_str().unwrap_or_default(), parsed.path()),
        Err(_) => false,
    }
}

/// `validateURL` from `utils.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_url(url: &str) -> bool {
    validate_url_with(url, false)
}

fn validate_url_with(url: &str, allow_private_networks: bool) -> bool {
    if url.len() > MAX_URL_LENGTH {
        return false;
    }
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.trim_end_matches('.').split('.').count() < 2 {
        return false;
    }
    // Literal private/loopback/link-local addresses are refused up front.
    // Hostnames are re-checked after DNS resolution before any connection.
    validate_public_host(host, allow_private_networks).is_ok()
}

/// `isPermittedRedirect` from `utils.ts`: same scheme, same port, no
/// credentials, and the same host after stripping a leading `www.`.
pub fn is_permitted_redirect(original: &str, redirect: &str) -> bool {
    let (Ok(original), Ok(redirect)) = (Url::parse(original), Url::parse(redirect)) else {
        return false;
    };
    if !matches!(original.scheme(), "http" | "https") || original.scheme() != redirect.scheme() {
        return false;
    }
    if redirect.scheme() != original.scheme() || redirect.port() != original.port() {
        return false;
    }
    if !redirect.username().is_empty() || redirect.password().is_some() {
        return false;
    }
    if redirect.host_str().is_none() {
        return false;
    }
    let strip = |host: Option<&str>| {
        host.unwrap_or_default()
            .trim_start_matches("www.")
            .to_owned()
    };
    strip(original.host_str()) == strip(redirect.host_str())
}

/// Reject loopback, RFC1918, link-local, CGNAT and other non-public addresses.
///
/// `allow_private_networks` is the explicit test-server escape hatch; callers
/// in production keep it `false`.
pub(crate) fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 198 && (18..=19).contains(&octets[1]))
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xffc0) == 0xfec0
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_forbidden_ip(IpAddr::V4(v4)))
        }
    }
}

fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Validate a hostname before connecting. Literal addresses are fully checked;
/// DNS names are checked by [`resolve_public_host`] after resolution.
pub(crate) fn validate_public_host(host: &str, allow_private_networks: bool) -> Result<()> {
    if allow_private_networks {
        return Ok(());
    }
    let host = normalize_host(host);
    if host.is_empty() {
        bail!("Invalid URL host");
    }
    if host == "localhost" || host.ends_with(".localhost") {
        bail!("Refusing to fetch the local host");
    }
    for suffix in [".local", ".internal", ".home.arpa"] {
        if host.ends_with(suffix) {
            bail!("Refusing to fetch a private host");
        }
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            bail!("Refusing to fetch a private address");
        }
    }
    Ok(())
}

/// Resolve `host` and refuse the request when *any* answer is a non-public
/// address. Callers pin the returned addresses on the client so that a later
/// DNS answer cannot redirect the connection (DNS rebinding).
pub(crate) fn resolve_public_host(
    host: &str,
    port: u16,
    allow_private_networks: bool,
) -> Result<Vec<SocketAddr>> {
    validate_public_host(host, allow_private_networks)?;
    let addresses: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .with_context(|| "could not resolve the host")?
        .collect();
    if addresses.is_empty() {
        bail!("could not resolve the host");
    }
    if !allow_private_networks
        && addresses
            .iter()
            .any(|address| is_forbidden_ip(address.ip()))
    {
        bail!("Refusing to fetch a host that resolves to a private address");
    }
    Ok(addresses)
}

/// Build a one-shot client whose DNS answers are pinned to the addresses that
/// passed [`resolve_public_host`]. System proxies are disabled because a proxy
/// resolves the name itself and would bypass the pin/guard.
pub(crate) fn build_pinned_client(
    timeout: Duration,
    redirect: reqwest::redirect::Policy,
    host: &str,
    addresses: &[SocketAddr],
) -> Result<Client> {
    let connect_timeout = timeout.min(Duration::from_secs(10));
    let mut builder = Client::builder()
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .redirect(redirect)
        .no_proxy();
    if host.parse::<IpAddr>().is_err() && !addresses.is_empty() {
        builder = builder.resolve_to_addrs(host, addresses);
    }
    builder.build().context("could not build the HTTP client")
}

/// Match the HTML media types the converter expects, ignoring parameters.
pub(crate) fn is_html_content_type(content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(mime.as_str(), "text/html" | "application/xhtml+xml")
}

/// `isBinaryContentType` from `utils/mcpOutputStorage.ts`.
pub fn is_binary_content_type(content_type: &str) -> bool {
    if content_type.is_empty() {
        return false;
    }
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("text/") {
        return false;
    }
    if mime.ends_with("+json") || mime == "application/json" {
        return false;
    }
    if mime.ends_with("+xml") || mime == "application/xml" {
        return false;
    }
    if mime.starts_with("application/javascript") {
        return false;
    }
    if mime == "application/x-www-form-urlencoded" {
        return false;
    }
    true
}

/// `formatFileSize` from `utils/format.ts`.
pub fn format_file_size(size_in_bytes: u64) -> String {
    let kb = size_in_bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{size_in_bytes} bytes");
    }
    let trim = |value: f64| {
        let text = format!("{value:.1}");
        text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
    };
    if kb < 1024.0 {
        return format!("{}KB", trim(kb));
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{}MB", trim(mb));
    }
    format!("{}GB", trim(mb / 1024.0))
}

/// Extension used when persisting binary response bodies.
pub fn extension_for_mime_type(mime: Option<&str>) -> String {
    let mime = mime
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let mapped = match mime.as_str() {
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" => "rar",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/octet-stream" => "bin",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "video/mp4" => "mp4",
        "video/mpeg" => "mpeg",
        "font/woff" => "woff",
        "font/woff2" => "woff2",
        "font/ttf" => "ttf",
        "font/otf" => "otf",
        other => {
            // Fall back to the subtype when it is a plain token.
            return match other.rsplit_once('/') {
                Some((_, subtype))
                    if !subtype.is_empty()
                        && subtype
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '-') =>
                {
                    subtype.replace('-', "")
                }
                _ => "bin".to_owned(),
            };
        }
    };
    mapped.to_owned()
}

/// Gate applied before any outbound request.
pub trait DomainGate: Send + Sync {
    fn check(&self, host: &str) -> Result<()>;

    /// Drop any internal cache. [`WebFetcher::clear_cache`] calls this so it
    /// matches legacy `clearWebFetchCache()`, which clears the URL cache and
    /// the hostname cache together.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn clear(&self) {}
}

/// Default gate: `https://api.anthropic.com/api/web/domain_info`.
pub struct AnthropicDomainGate {
    pub skip: bool,
    pub timeout: Duration,
    client: Client,
}

impl AnthropicDomainGate {
    pub fn new(skip: bool, timeout: Duration) -> Result<Self> {
        let client = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("could not build the WebFetch domain-check client")?;
        Ok(Self {
            skip,
            timeout,
            client,
        })
    }
}

const DOMAIN_CHECK_FAILED: &str =
    "This may be due to network restrictions or enterprise security policies blocking claude.ai.";

impl DomainGate for AnthropicDomainGate {
    fn check(&self, host: &str) -> Result<()> {
        if self.skip {
            return Ok(());
        }
        let url = format!(
            "https://api.anthropic.com/api/web/domain_info?domain={}",
            url_encode(host)
        );
        let response = self.client.get(&url).timeout(self.timeout).send();
        let Ok(response) = response else {
            bail!("Unable to verify if domain {host} is safe to fetch. {DOMAIN_CHECK_FAILED}");
        };
        if response.status().as_u16() != 200 {
            bail!("Unable to verify if domain {host} is safe to fetch. {DOMAIN_CHECK_FAILED}");
        }
        if let Some(length) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            if length > MAX_DOMAIN_CHECK_BYTES as u64 {
                bail!("Unable to verify if domain {host} is safe to fetch. {DOMAIN_CHECK_FAILED}");
            }
        }
        let mut body = Vec::new();
        if response
            .take(MAX_DOMAIN_CHECK_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .is_err()
            || body.len() > MAX_DOMAIN_CHECK_BYTES
        {
            bail!("Unable to verify if domain {host} is safe to fetch. {DOMAIN_CHECK_FAILED}");
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if body["can_fetch"] == Value::Bool(true) {
            return Ok(());
        }
        bail!("Claude Code is unable to fetch from {host}")
    }
}

/// Clock seam so the 5-minute domain-check TTL is testable without sleeping.
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Insertion-ordered hostname cache. Legacy `lru-cache` v11.2.7 semantics
/// verified under bun 1.4.0 (probe `.tmp-vim-probe/domain-cache-probe.mjs`):
/// `has()` — the only membership test legacy uses — neither refreshes an
/// entry's recency nor extends its TTL, so eviction order is plain insertion
/// order and the TTL runs from the successful check. Stale entries keep
/// occupying capacity until they are touched or evicted.
#[derive(Default)]
struct HostCache {
    /// hostname -> (inserted_at, insertion sequence)
    hosts: HashMap<String, (Instant, u64)>,
    next_seq: u64,
}

impl HostCache {
    /// `DOMAIN_CHECK_CACHE.has(domain)`: a hit must be allowed *and* fresh.
    fn is_allowed(&mut self, host: &str, now: Instant, ttl: Duration) -> bool {
        match self.hosts.get(host) {
            Some(&(inserted, _)) if is_fresh(inserted, now, ttl) => true,
            Some(_) => {
                self.hosts.remove(host);
                false
            }
            None => false,
        }
    }

    fn insert_allowed(&mut self, host: &str, now: Instant, max_entries: usize) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.hosts.insert(host.to_owned(), (now, seq));
        // lru-cache enforces `max` on every set; with no recency updates on
        // hits, the least-recently-inserted entry is the victim.
        while self.hosts.len() > max_entries {
            let Some(oldest) = self
                .hosts
                .iter()
                .min_by_key(|(_, (_, seq))| *seq)
                .map(|(host, _)| host.clone())
            else {
                break;
            };
            self.hosts.remove(&oldest);
        }
    }
}

/// `isStale` from lru-cache: stale only once the elapsed time exceeds the TTL.
fn is_fresh(inserted: Instant, now: Instant, ttl: Duration) -> bool {
    match now.checked_duration_since(inserted) {
        Some(elapsed) => elapsed <= ttl,
        // An injected clock that moved backwards counts as fresh.
        None => true,
    }
}

/// `DOMAIN_CHECK_CACHE` from `utils.ts:75`: hostname-keyed preflight cache
/// that avoids re-hitting `api.anthropic.com` for two paths on one domain.
/// Only `allowed` outcomes are cached — blocked and failed checks re-run on
/// the next attempt.
///
/// Legacy keeps this in module scope; here it lives on the gate, which every
/// clone of a [`WebFetcher`] shares (the same per-instance choice the URL
/// cache already makes) and which [`WebFetcher::clear_cache`] clears.
pub struct CachingDomainGate {
    inner: Arc<dyn DomainGate>,
    clock: Clock,
    ttl: Duration,
    max_entries: usize,
    cache: Mutex<HostCache>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CachingDomainGate {
    pub fn new(inner: Arc<dyn DomainGate>, ttl: Duration, max_entries: usize) -> Self {
        let clock: Clock = Arc::new(Instant::now);
        Self {
            inner,
            clock,
            ttl,
            max_entries,
            cache: Mutex::new(HostCache::default()),
        }
    }

    /// Replace the clock (test seam for the 5-minute TTL).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Number of cached hostnames (stale entries included, like lru-cache's
    /// `size` before a lazy purge).
    pub fn len(&self) -> usize {
        self.cache
            .lock()
            .map(|cache| cache.hosts.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl DomainGate for CachingDomainGate {
    fn check(&self, host: &str) -> Result<()> {
        let now = (self.clock)();
        if let Ok(mut cache) = self.cache.lock() {
            if cache.is_allowed(host, now, self.ttl) {
                return Ok(());
            }
        }
        self.inner.check(host)?;
        // Legacy sets the entry after the response arrives, so the TTL is
        // anchored at this moment, not at the start of the check.
        let inserted_at = (self.clock)();
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert_allowed(host, inserted_at, self.max_entries);
        }
        Ok(())
    }

    fn clear(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            *cache = HostCache::default();
        }
    }
}

/// Turn fetched Markdown into the text returned to the model.
///
/// This seam replaces the legacy `queryHaiku` call in `applyPromptToMarkdown`
/// (`src/tools/WebFetchTool/utils.ts`). `prompt` is the exact secondary-model
/// user prompt built by [`make_secondary_model_prompt`]; `markdown` is the
/// truncated body it was built from and `preapproved` its preapproval flag,
/// passed through for processors that want the raw parts.
///
/// A processor backed by a fast model should map the assistant message's
/// `content` array through [`model_reply_text`], so a content-free reply
/// yields [`NO_RESPONSE_FROM_MODEL`] exactly like legacy instead of an error.
/// (Legacy additionally throws `AbortError` when the request was aborted
/// before the reply; this layer has no abort signal.)
pub trait PromptProcessor: Send + Sync {
    fn apply(&self, prompt: &str, markdown: &str, preapproved: bool) -> Result<String>;
}

/// `applyPromptToMarkdown`'s fallback literal (`utils.ts:529`), returned when
/// the secondary model answers with no content block (or a first block that
/// carries no `text`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_RESPONSE_FROM_MODEL: &str = "No response from model";

/// Maps the `content` array of the secondary model's assistant message to the
/// text WebFetch returns, mirroring the tail of `applyPromptToMarkdown`: only
/// the first block is inspected, and it must carry a `text` field. An empty
/// `text` string is returned as-is — the fallback is only for a missing
/// (non-text) first block.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn model_reply_text(content: &Value) -> String {
    if let Some(Value::Object(block)) = content.as_array().and_then(|blocks| blocks.first()) {
        if let Some(Value::String(text)) = block.get("text") {
            return text.clone();
        }
    }
    NO_RESPONSE_FROM_MODEL.to_owned()
}

/// Builds the exact secondary-model prompt the legacy tool sends.
pub fn make_secondary_model_prompt(
    markdown_content: &str,
    prompt: &str,
    is_preapproved_domain: bool,
) -> String {
    let guidelines = if is_preapproved_domain {
        "Provide a concise response based on the content above. Include relevant details, code examples, and documentation excerpts as needed.".to_owned()
    } else {
        "Provide a concise response based only on the content above. In your response:\n - Enforce a strict 125-character maximum for quotes from any source document. Open Source Software is ok as long as we respect the license.\n - Use quotation marks for exact language from articles; any language outside of the quotation should never be word-for-word the same.\n - You are not a lawyer and never comment on the legality of your own prompts and responses.\n - Never produce or reproduce exact song lyrics.".to_owned()
    };
    format!("\nWeb page content:\n---\n{markdown_content}\n---\n\n{prompt}\n\n{guidelines}\n")
}

/// Degradation used when no model-backed processor is installed: return the
/// (truncated) Markdown verbatim.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PassthroughProcessor;

impl PromptProcessor for PassthroughProcessor {
    fn apply(&self, _prompt: &str, markdown: &str, _preapproved: bool) -> Result<String> {
        Ok(truncate_markdown(markdown, MAX_MARKDOWN_LENGTH))
    }
}

pub fn truncate_markdown(content: &str, max: usize) -> String {
    // Legacy compares and slices with JavaScript `String.length` /
    // `slice(0, MAX_MARKDOWN_LENGTH)`, which count UTF-16 code units, not
    // bytes: a 60K-character CJK page is under the limit in legacy even though
    // it is 180KB of UTF-8.
    if utf16_len(content) > max {
        let boundary = floor_utf16_boundary(content, max);
        format!(
            "{}\n\n[Content truncated due to length...]",
            &content[..boundary]
        )
    } else {
        content.to_owned()
    }
}

/// Number of UTF-16 code units, matching JavaScript `String.length`.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// Byte index of the last `char` boundary whose cumulative UTF-16 length does
/// not exceed `max`. Legacy would split a surrogate pair that straddles the
/// boundary (producing a lone surrogate); a Rust `String` cannot hold one, so
/// the straddling character is dropped instead.
fn floor_utf16_boundary(value: &str, max: usize) -> usize {
    let mut units = 0;
    for (index, ch) in value.char_indices() {
        let next = units + ch.len_utf16();
        if next > max {
            return index;
        }
        units = next;
    }
    value.len()
}

fn floor_char_boundary(value: &str, mut index: usize) -> usize {
    if index >= value.len() {
        return value.len();
    }
    while index > 0 && !value.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Never echo embedded credentials back to the model in a redirect report.
fn redact_url_credentials(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_owned();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_owned();
    }
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.to_string()
}

/// Settings the tool layer receives from the session, as opposed to the
/// hard-coded network limits in [`WebConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebSettings {
    /// Legacy `skipWebFetchPreflight` (`src/tools/WebFetchTool/utils.ts:387`):
    /// when true the `api.anthropic.com/api/web/domain_info` check is skipped.
    /// The key is optional and its absent/false value runs the check.
    pub skip_preflight: bool,
    /// Legacy upgrades every `http:` URL to `https:` unconditionally
    /// (`utils.ts:375-379`, and `prompt.ts:14` documents that behaviour), so
    /// this is on by default. There is no legacy setting for it; the
    /// environment override below exists only for plaintext loopback fixtures.
    pub upgrade_http_to_https: bool,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            skip_preflight: false,
            upgrade_http_to_https: true,
        }
    }
}

impl WebSettings {
    /// Production constructor: the already-resolved `skipWebFetchPreflight`
    /// value plus the local-fixture override for the upgrade. Nothing else in
    /// the process changes WebFetch behaviour.
    pub fn from_environment(skip_preflight: bool) -> Self {
        Self {
            skip_preflight,
            upgrade_http_to_https: upgrade_http_to_https_from_env(),
        }
    }
}

/// `CODENESS_WEB_FETCH_UPGRADE_HTTP_TO_HTTPS` — Rust-only seam for fixtures that
/// serve plaintext HTTP on loopback. Only an explicit falsey value (`0`,
/// `false`, `off`, `no`) disables legacy's upgrade; unset and every other value
/// keep it on. This is not a legacy setting and is not part of the settings
/// schema.
pub fn upgrade_http_to_https_from_env() -> bool {
    upgrade_http_to_https_for(
        std::env::var("CODENESS_WEB_FETCH_UPGRADE_HTTP_TO_HTTPS")
            .ok()
            .as_deref(),
    )
}

fn upgrade_http_to_https_for(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

/// Configuration for the network tools.
#[derive(Clone)]
pub struct WebConfig {
    pub user_agent: String,
    pub fetch_timeout: Duration,
    pub max_content_bytes: usize,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub max_url_length: usize,
    pub max_markdown_length: usize,
    pub max_redirects: usize,
    /// Test-only escape hatch for plaintext loopback fixtures. Production
    /// keeps this `false`, which makes WebFetch refuse loopback, RFC1918,
    /// link-local and other non-public destinations.
    pub allow_private_networks: bool,
    /// Legacy upgrades `http:` URLs to `https:` before fetching. Disable this
    /// only for local test servers that speak plaintext HTTP.
    pub upgrade_http_to_https: bool,
    pub tool_results_dir: PathBuf,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            user_agent: format!(
                "codeness/{}",
                option_env!("CARGO_PKG_VERSION").unwrap_or("0.0.0")
            ),
            fetch_timeout: FETCH_TIMEOUT,
            max_content_bytes: MAX_HTTP_CONTENT_LENGTH,
            max_url_length: MAX_URL_LENGTH,
            max_markdown_length: MAX_MARKDOWN_LENGTH,
            max_redirects: MAX_REDIRECTS,
            allow_private_networks: false,
            upgrade_http_to_https: true,
            tool_results_dir: std::env::temp_dir().join("codeness-tool-results"),
        }
    }
}

impl WebConfig {
    /// [`WebConfig::default`] with the session's upgrade verdict applied.
    pub fn with_settings(settings: WebSettings) -> Self {
        Self {
            upgrade_http_to_https: settings.upgrade_http_to_https,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedContent {
    pub content: String,
    pub bytes: usize,
    pub code: u16,
    pub code_text: String,
    pub content_type: String,
    pub persisted_path: Option<PathBuf>,
    pub persisted_size: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectInfo {
    pub original_url: String,
    pub redirect_url: String,
    pub status_code: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchOutcome {
    Content(FetchedContent),
    Redirect(RedirectInfo),
}

/// A raw response body before Markdown conversion.
struct RawResponse {
    code: u16,
    code_text: String,
    content_type: String,
    body: Vec<u8>,
}

enum RawFetch {
    Response(Box<RawResponse>),
    Redirect(RedirectInfo),
}

#[derive(Clone, Debug, Default)]
struct CacheEntry {
    bytes: usize,
    code: u16,
    code_text: String,
    content: String,
    content_type: String,
    persisted_path: Option<PathBuf>,
    persisted_size: Option<u64>,
}

/// 15-minute, 50 MB response cache keyed by the original URL.
#[derive(Default)]
struct UrlCache {
    entries: HashMap<String, (Instant, usize, CacheEntry)>,
    total_bytes: usize,
}

impl UrlCache {
    fn get(&mut self, url: &str) -> Option<CacheEntry> {
        let (inserted, size, entry) = self.entries.get(url)?.clone();
        if inserted.elapsed() > CACHE_TTL {
            self.entries.remove(url);
            self.total_bytes = self.total_bytes.saturating_sub(size);
            return None;
        }
        Some(entry)
    }

    fn set(&mut self, url: &str, entry: CacheEntry, size: usize) {
        let size = size.max(1);
        if let Some((_, previous, _)) = self.entries.remove(url) {
            self.total_bytes = self.total_bytes.saturating_sub(previous);
        }
        self.entries
            .insert(url.to_owned(), (Instant::now(), size, entry));
        self.total_bytes += size;
        while (self.total_bytes > MAX_CACHE_BYTES || self.entries.len() > MAX_CACHE_ENTRIES)
            && !self.entries.is_empty()
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (inserted, _, _))| *inserted)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((_, size, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(size);
            }
        }
    }
}

/// Stateful WebFetch fetcher: cache, HTTP client and domain gate.
///
/// Cloning shares the response cache, the gate and the prompt processor, so a
/// forked executor keeps hitting the same cache.
#[derive(Clone)]
pub struct WebFetcher {
    config: WebConfig,
    gate: Arc<dyn DomainGate>,
    processor: Option<Arc<dyn PromptProcessor>>,
    cache: Arc<Mutex<UrlCache>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WebFetcher {
    pub fn new(config: WebConfig, gate: Arc<dyn DomainGate>) -> Result<Self> {
        Ok(Self {
            config,
            gate,
            processor: None,
            cache: Arc::new(Mutex::new(UrlCache::default())),
        })
    }

    /// Build a fetcher with the production Anthropic domain gate, wrapped in
    /// the legacy 5-minute hostname cache.
    pub fn with_anthropic_gate(config: WebConfig, skip_preflight: bool) -> Result<Self> {
        let inner: Arc<dyn DomainGate> = Arc::new(AnthropicDomainGate::new(
            skip_preflight,
            DOMAIN_CHECK_TIMEOUT,
        )?);
        let gate = Arc::new(CachingDomainGate::new(
            inner,
            DOMAIN_CHECK_TTL,
            DOMAIN_CHECK_CACHE_MAX,
        ));
        Self::new(config, gate)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn config(&self) -> &WebConfig {
        &self.config
    }

    pub fn set_prompt_processor(&mut self, processor: Arc<dyn PromptProcessor>) {
        self.processor = Some(processor);
    }

    /// Clear the URL cache and the domain gate's hostname cache, matching
    /// legacy `clearWebFetchCache()` from `utils.ts`.
    pub fn clear_cache(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            *cache = UrlCache::default();
        }
        self.gate.clear();
    }

    /// Replace the domain gate, keeping the rest of the configuration.
    pub fn with_gate(mut self, gate: Arc<dyn DomainGate>) -> Self {
        self.gate = gate;
        self
    }

    /// `getURLMarkdownContent` from `utils.ts`.
    pub fn fetch(&self, url: &str) -> Result<FetchOutcome> {
        if !validate_url_with(url, self.config.allow_private_networks) {
            bail!("Invalid URL");
        }
        if let Ok(mut cache) = self.cache.lock() {
            if let Some(entry) = cache.get(url) {
                return Ok(FetchOutcome::Content(FetchedContent {
                    content: entry.content,
                    bytes: entry.bytes,
                    code: entry.code,
                    code_text: entry.code_text,
                    content_type: entry.content_type,
                    persisted_path: entry.persisted_path,
                    persisted_size: entry.persisted_size,
                }));
            }
        }
        let mut upgraded = url.to_owned();
        if let Ok(parsed) = Url::parse(url) {
            if parsed.scheme() == "http" && self.config.upgrade_http_to_https {
                let mut https = parsed.clone();
                let _ = https.set_scheme("https");
                upgraded = https.to_string();
            }
        }
        let response = match self.get_with_permitted_redirects(&upgraded, 0)? {
            RawFetch::Redirect(info) => return Ok(FetchOutcome::Redirect(info)),
            RawFetch::Response(response) => *response,
        };
        let bytes = response.body.len();
        let content_type = response.content_type.clone();
        let binary = is_binary_content_type(&content_type);
        let persisted = if binary {
            self.persist_binary(&response.body, &content_type).ok()
        } else {
            None
        };
        let (markdown, content_bytes) = if binary {
            // Never hand raw binary bytes to the model as text; `execute`
            // reports the persisted file instead.
            (String::new(), bytes)
        } else {
            let decoded = String::from_utf8_lossy(&response.body).into_owned();
            if is_html_content_type(&content_type) {
                let input = if decoded.len() > MAX_HTML_CONVERSION_BYTES {
                    let end = floor_char_boundary(&decoded, MAX_HTML_CONVERSION_BYTES);
                    format!(
                        "{}\n\n[Content truncated due to length...]",
                        &decoded[..end]
                    )
                } else {
                    decoded
                };
                let converted = html_to_markdown(&input);
                let length = converted.len();
                (converted, length)
            } else {
                (decoded, bytes)
            }
        };
        let entry = CacheEntry {
            bytes,
            code: response.code,
            code_text: response.code_text.clone(),
            content: markdown.clone(),
            content_type: content_type.clone(),
            persisted_path: persisted.as_ref().map(|(path, _)| path.clone()),
            persisted_size: persisted.as_ref().map(|(_, size)| *size),
        };
        if let Ok(mut cache) = self.cache.lock() {
            cache.set(url, entry, content_bytes);
        }
        Ok(FetchOutcome::Content(FetchedContent {
            content: markdown,
            bytes,
            code: response.code,
            code_text: response.code_text,
            content_type,
            persisted_path: persisted.as_ref().map(|(path, _)| path.clone()),
            persisted_size: persisted.map(|(_, size)| size),
        }))
    }

    /// `getWithPermittedRedirects`: follow same-host hops, report cross-host ones.
    fn get_with_permitted_redirects(&self, url: &str, depth: usize) -> Result<RawFetch> {
        if depth > self.config.max_redirects {
            bail!(
                "Too many redirects (exceeded {})",
                self.config.max_redirects
            );
        }
        let parsed = Url::parse(url).context("invalid URL")?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("Refusing to fetch a non-HTTP URL");
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("Refusing to fetch a URL with embedded credentials");
        }
        let host = parsed.host_str().unwrap_or_default();
        let port = parsed.port_or_known_default().context("invalid URL port")?;
        validate_public_host(host, self.config.allow_private_networks)?;
        // Domain-gate failures are user-facing and must not be swallowed.
        self.gate.check(host)?;
        let addresses = resolve_public_host(host, port, self.config.allow_private_networks)?;
        let client = build_pinned_client(
            self.config.fetch_timeout,
            reqwest::redirect::Policy::none(),
            host,
            &addresses,
        )?;
        let response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "text/markdown, text/html, */*")
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::USER_AGENT, &self.config.user_agent)
            .send()
            .with_context(|| "could not fetch the URL")?;
        let status = response.status();
        if matches!(status.as_u16(), 301 | 302 | 307 | 308) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let Some(location) = location else {
                bail!("Redirect missing Location header");
            };
            let base = Url::parse(url)?;
            let redirect_url = base
                .join(&location)
                .map(|url| url.to_string())
                .unwrap_or(location);
            if is_permitted_redirect(url, &redirect_url) {
                return self.get_with_permitted_redirects(&redirect_url, depth + 1);
            }
            return Ok(RawFetch::Redirect(RedirectInfo {
                original_url: url.to_owned(),
                redirect_url: redact_url_credentials(&redirect_url),
                status_code: status.as_u16(),
            }));
        }
        if status.as_u16() == 403
            && response
                .headers()
                .get("x-proxy-error")
                .and_then(|value| value.to_str().ok())
                == Some("blocked-by-allowlist")
        {
            let host = Url::parse(url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_owned))
                .unwrap_or_default();
            bail!(
                "{}",
                json!({
                    "error_type": "EGRESS_BLOCKED",
                    "domain": host,
                    "message": format!("Access to {host} is blocked by the network egress proxy."),
                })
            );
        }
        // axios' default `validateStatus` rejects everything outside 2xx, so a
        // 404/500 (or a 3xx the redirect list above does not handle, e.g. 303)
        // reaches the caller as `Request failed with status code N`. Verified
        // against axios under bun 1.4.0 with `maxRedirects: 0`.
        if !(200..300).contains(&status.as_u16()) {
            bail!("Request failed with status code {}", status.as_u16());
        }
        let code_text = status.canonical_reason().unwrap_or_default().to_owned();
        // This build has no gzip/brotli/deflate features; a compressed body
        // would be handed to the converter as binary noise. Ask for identity
        // and refuse anything else rather than silently corrupting content.
        if let Some(encoding) = response.headers().get(reqwest::header::CONTENT_ENCODING) {
            let encoding = encoding.to_str().unwrap_or("").trim();
            if !encoding.is_empty() && !encoding.eq_ignore_ascii_case("identity") {
                bail!("Unsupported content encoding");
            }
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        if let Some(length) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
        {
            if length > self.config.max_content_bytes as u64 {
                bail!(
                    "maxContentLength size of {} exceeded",
                    self.config.max_content_bytes
                );
            }
        }
        let mut body = Vec::new();
        response
            .take(self.config.max_content_bytes as u64 + 1)
            .read_to_end(&mut body)
            .context("could not read the response body")?;
        if body.len() > self.config.max_content_bytes {
            bail!(
                "maxContentLength size of {} exceeded",
                self.config.max_content_bytes
            );
        }
        Ok(RawFetch::Response(Box::new(RawResponse {
            code: status.as_u16(),
            code_text,
            content_type,
            body,
        })))
    }

    fn persist_binary(&self, bytes: &[u8], content_type: &str) -> Result<(PathBuf, u64)> {
        fs::create_dir_all(&self.config.tool_results_dir)
            .context("could not create the tool-results directory")?;
        let extension = extension_for_mime_type(Some(content_type));
        let path =
            self.config
                .tool_results_dir
                .join(format!("webfetch-{}.{}", unique_token(), extension));
        fs::write(&path, bytes).context("could not persist the binary response body")?;
        Ok((path, bytes.len() as u64))
    }

    /// Execute a `WebFetch` call and return the text for the `tool_result`.
    pub fn execute(&self, input: &Value) -> Result<String> {
        let url = Workspace::input_str(input, "url")?;
        let prompt = Workspace::input_str(input, "prompt")?;
        if Url::parse(url).is_err() {
            bail!("Error: Invalid URL \"{url}\". The URL provided could not be parsed.");
        }
        match self.fetch(url)? {
            FetchOutcome::Redirect(info) => {
                let status_text = match info.status_code {
                    301 => "Moved Permanently",
                    308 => "Permanent Redirect",
                    307 => "Temporary Redirect",
                    _ => "Found",
                };
                Ok(format!(
                    "REDIRECT DETECTED: The URL redirects to a different host.\n\nOriginal URL: {}\nRedirect URL: {}\nStatus: {} {}\n\nTo complete your request, I need to fetch content from the redirected URL. Please use WebFetch again with these parameters:\n- url: \"{}\"\n- prompt: \"{}\"",
                    info.original_url,
                    info.redirect_url,
                    info.status_code,
                    status_text,
                    info.redirect_url,
                    prompt
                ))
            }
            FetchOutcome::Content(fetched) => {
                let preapproved = is_preapproved_url(url);
                let mut result = if preapproved
                    && fetched.content_type.contains("text/markdown")
                    && utf16_len(&fetched.content) < self.config.max_markdown_length
                {
                    fetched.content.clone()
                } else {
                    // `applyPromptToMarkdown` (utils.ts): truncate, then build
                    // the secondary-model user prompt and hand it to the model.
                    let truncated =
                        truncate_markdown(&fetched.content, self.config.max_markdown_length);
                    match &self.processor {
                        Some(processor) => {
                            let model_prompt =
                                make_secondary_model_prompt(&truncated, prompt, preapproved);
                            processor.apply(&model_prompt, &truncated, preapproved)?
                        }
                        None => truncated,
                    }
                };
                if let Some(path) = &fetched.persisted_path {
                    result.push_str(&format!(
                        "\n\n[Binary content ({}, {}) also saved to {}]",
                        fetched.content_type,
                        format_file_size(fetched.persisted_size.unwrap_or(fetched.bytes as u64)),
                        path.display()
                    ));
                }
                Ok(result)
            }
        }
    }
}

fn unique_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{}-{:x}", nanos, std::process::id())
}

/// Percent-encode a query component, matching `encodeURIComponent`.
fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `prompt()` from `WebFetchTool.ts` + `DESCRIPTION` from `prompt.ts`,
/// concatenated exactly as legacy sends them to the model.
const WEB_FETCH_DESCRIPTION: &str = concat!(
    "IMPORTANT: WebFetch WILL FAIL for authenticated or private URLs. Before using this tool, check if the URL points to an authenticated service (e.g. Google Docs, Confluence, Jira, GitHub). If so, look for a specialized MCP tool that provides authenticated access.\n",
    "\n- Fetches content from a specified URL and processes it using an AI model\n",
    "- Takes a URL and a prompt as input\n",
    "- Fetches the URL content, converts HTML to markdown\n",
    "- Processes the content with the prompt using a small, fast model\n",
    "- Returns the model's response about the content\n",
    "- Use this tool when you need to retrieve and analyze web content\n",
    "\nUsage notes:\n",
    "  - IMPORTANT: If an MCP-provided web fetch tool is available, prefer using that tool instead of this one, as it may have fewer restrictions.\n",
    "  - The URL must be a fully-formed valid URL\n",
    "  - HTTP URLs will be automatically upgraded to HTTPS\n",
    "  - The prompt should describe what information you want to extract from the page\n",
    "  - This tool is read-only and does not modify any files\n",
    "  - Results may be summarized if the content is very large\n",
    "  - Includes a self-cleaning 15-minute cache for faster responses when repeatedly accessing the same URL\n",
    "  - When a URL redirects to a different host, the tool will inform you and provide the redirect URL in a special format. You should then make a new WebFetch request with the redirect URL to fetch the content.\n",
    "  - For GitHub URLs, prefer using the gh CLI via Bash instead (e.g., gh pr view, gh issue view, gh api).\n",
);

pub(crate) fn definition() -> super::ToolDefinition {
    super::ToolDefinition::new(
        WEB_FETCH_TOOL_NAME,
        WEB_FETCH_DESCRIPTION,
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "format": "uri", "description": "The URL to fetch content from"},
                "prompt": {"type": "string", "description": "The prompt to run on the fetched content"}
            },
            "required": ["url", "prompt"],
            "additionalProperties": false
        }),
    )
}










































































































































































































































































































































































































































































































































































































































































































































































































































































 
