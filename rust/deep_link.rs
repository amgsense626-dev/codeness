//! `claude-cli://open` parser/builder (`src/utils/deepLink/parseDeepLink.ts`)
//! and the `--handle-uri` trampoline half of
//! `src/utils/deepLink/protocolHandler.ts:36-75,117-136`.
//!
//! Ported here:
//!   * the scheme/colon normalization (`parseDeepLink.ts:85-96`),
//!   * the WHATWG `URL`/`URLSearchParams` behaviour the parser depends on
//!     (`:98-111`): `+`→space form decoding, forgiving percent escapes, the
//!     first value winning for a repeated key, the fragment ending the query,
//!     and the host being compared verbatim to `open`,
//!   * the cwd/repo/query validation and its exact error text (`:113-152`),
//!   * `buildDeepLink`'s `URLSearchParams` serialization (`:158-169`),
//!   * `resolveCwd`'s explicit-cwd → MRU-clone → home precedence (`:117-136`)
//!     through the `commands.rs` owners that already ported it, and
//!   * the child handshake argv legacy's terminal launcher builds
//!     (`terminalLauncher.ts:232-241`).
//!
//! Deliberately not ported (named in the lane scope): terminal-emulator
//! detection/launch (`terminalLauncher.ts`), OS protocol registration
//! (`registerProtocol.ts`), the macOS Apple-Event entry
//! (`protocolHandler.ts:84-105`), and the banner/FETCH_HEAD freshness read
//! (`banner.ts:88-111`). Consequently `--deep-link-last-fetch` is not passed
//! to the child even though the flag is declared: its only producer is that
//! unported banner helper. The handoff re-executes the current binary in the
//! resolved cwd with the same `--deep-link-origin`/`--deep-link-repo`/
//! `--prefill` argv the launcher would use.

use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use regex::Regex;

/// `DEEP_LINK_PROTOCOL` (`parseDeepLink.ts:23`).
pub const DEEP_LINK_PROTOCOL: &str = "claude-cli";

/// `MAX_QUERY_LENGTH` (`parseDeepLink.ts:70`).
const MAX_QUERY_LENGTH: usize = 5000;

/// `MAX_CWD_LENGTH` (`parseDeepLink.ts:77`).
const MAX_CWD_LENGTH: usize = 4096;

/// A bound before percent-decoding or repeated sanitization. Legitimate links
/// are far smaller; this keeps a protocol invocation from becoming an
/// allocation/CPU sink.
const MAX_URI_LENGTH: usize = 64 * 1024;

/// `MAX_ITERATIONS` in `partiallySanitizeUnicode`
/// (`src/utils/sanitization.ts:29`).
const MAX_SANITIZE_ITERATIONS: usize = 10;

/// The parsed action (`DeepLinkAction`, `parseDeepLink.ts:25-29`).
///
/// `Some("")` is meaningful: `searchParams.get()` returns `""` for a present
/// but empty parameter and legacy's `?? undefined` only turns an absent one
/// into `undefined`. Consumers use truthiness (`if (action.cwd)`), which is why
/// [`resolve_handoff_with`] treats `""` as absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeepLinkAction {
    pub query: Option<String>,
    pub cwd: Option<String>,
    pub repo: Option<String>,
}

/// `parseDeepLink` (`parseDeepLink.ts:84-153`). The `Err` payload is the
/// legacy `Error.message`, which is what `--handle-uri` prints.
pub fn parse_deep_link(uri: &str) -> Result<DeepLinkAction, String> {
    if utf16_len(uri) > MAX_URI_LENGTH {
        return Err(format!(
            "Deep link exceeds the maximum length of {MAX_URI_LENGTH} characters"
        ));
    }
    // `uri.startsWith(protocol + '://') ? uri : startsWith(protocol + ':') ?
    //  uri.replace(protocol + ':', protocol + '://') : null` (`:86-90`).
    // String.prototype.replace with a string pattern replaces the first
    // occurrence, and the scheme test guarantees it is the prefix.
    let normalized = if uri.starts_with("claude-cli://") {
        uri.to_owned()
    } else if let Some(rest) = uri.strip_prefix("claude-cli:") {
        format!("{DEEP_LINK_PROTOCOL}://{rest}")
    } else {
        return Err(format!(
            "Invalid deep link: expected {DEEP_LINK_PROTOCOL}:// scheme, got \"{uri}\""
        ));
    };

    let parsed =
        parse_url(&normalized).ok_or_else(|| format!("Invalid deep link URL: \"{uri}\""))?;

    if parsed.hostname != "open" {
        return Err(format!("Unknown deep link action: \"{}\"", parsed.hostname));
    }

    let cwd = parsed.query_param("cwd");
    let repo = parsed.query_param("repo");
    let raw_query = parsed.query_param("q");

    // `if (cwd && !cwd.startsWith('/') && !/^[a-zA-Z]:[/\\]/.test(cwd))`
    // (`:114-118`).
    if let Some(cwd) = cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        if !is_absolute_cwd(cwd) {
            return Err(format!(
                "Invalid cwd in deep link: must be an absolute path, got \"{cwd}\""
            ));
        }
        // `containsControlChars(cwd)` (`:121-123`).
        if contains_control_chars(cwd) {
            return Err("Deep link cwd contains disallowed control characters".to_owned());
        }
        // `cwd.length > MAX_CWD_LENGTH`; JS `.length` is UTF-16 code units.
        let length = utf16_len(cwd);
        if length > MAX_CWD_LENGTH {
            return Err(format!(
                "Deep link cwd exceeds {MAX_CWD_LENGTH} characters (got {length})"
            ));
        }
    }

    if let Some(repo) = repo.as_deref().filter(|repo| !repo.is_empty())
        && !is_repo_slug(repo)
    {
        return Err(format!(
            "Invalid repo in deep link: expected \"owner/repo\", got \"{repo}\""
        ));
    }

    // `if (rawQuery && rawQuery.trim().length > 0)` (`:138-150`).
    let query = match raw_query.as_deref().filter(|raw| !raw.is_empty()) {
        Some(raw) => {
            let trimmed = js_trim(raw);
            if utf16_len(trimmed) == 0 {
                None
            } else {
                // `partiallySanitizeUnicode(rawQuery.trim())` (`:141`).
                let query = partially_sanitize_unicode(trimmed)?;
                if contains_control_chars(&query) {
                    return Err("Deep link query contains disallowed control characters".to_owned());
                }
                let length = utf16_len(&query);
                if length > MAX_QUERY_LENGTH {
                    return Err(format!(
                        "Deep link query exceeds {MAX_QUERY_LENGTH} characters (got {length})"
                    ));
                }
                Some(query)
            }
        }
        None => None,
    };

    Ok(DeepLinkAction { query, cwd, repo })
}

/// `buildDeepLink` (`parseDeepLink.ts:158-169`): `URLSearchParams.set` in the
/// order q, cwd, repo, and falsy values are skipped exactly like legacy's
/// `if (action.query)` checks.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_deep_link(action: &DeepLinkAction) -> String {
    let mut url = format!("{DEEP_LINK_PROTOCOL}://open");
    let mut separator = '?';
    for (key, value) in [
        ("q", action.query.as_deref()),
        ("cwd", action.cwd.as_deref()),
        ("repo", action.repo.as_deref()),
    ] {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        url.push(separator);
        separator = '&';
        url.push_str(key);
        url.push('=');
        url.push_str(&search_param_encode(value));
    }
    url
}

/// The child invocation legacy's terminal launcher builds
/// (`terminalLauncher.ts:232-241`). `resolved_repo` is the MRU hit, not merely
/// the requested slug: a `?repo=` that fell through to home must not be echoed.
pub fn handoff_args(action: &DeepLinkAction, resolved_repo: Option<&str>) -> Vec<String> {
    let mut args = vec!["--deep-link-origin".to_owned()];
    if let Some(repo) = resolved_repo.filter(|repo| !repo.is_empty()) {
        args.push("--deep-link-repo".to_owned());
        args.push(repo.to_owned());
    }
    if let Some(query) = action.query.as_deref().filter(|query| !query.is_empty()) {
        args.push("--prefill".to_owned());
        args.push(query.to_owned());
    }
    args
}

/// One planned child launch: the resolved cwd plus the handshake argv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handoff {
    pub cwd: String,
    pub args: Vec<String>,
}

/// `resolveCwd` + `launchInTerminal`'s argv, with the config/filesystem inputs
/// injected so the precedence is testable without a real global config.
pub fn resolve_handoff_with(
    action: &DeepLinkAction,
    known_paths: impl FnOnce(&str) -> Vec<String>,
    path_exists: impl Fn(&str) -> bool,
    home: &str,
) -> Handoff {
    let resolved = crate::commands::resolve_deep_link_cwd(
        action.cwd.as_deref(),
        action.repo.as_deref(),
        known_paths,
        path_exists,
        home,
    );
    Handoff {
        cwd: resolved.cwd().to_owned(),
        args: handoff_args(action, resolved.resolved_repo()),
    }
}

/// Production resolver: the MRU store is the legacy global config
/// (`getKnownPathsForRepo`, `githubRepoPathMapping.ts:83-87`), and the
/// fallback is the Windows home directory (`homedir()`).
pub fn resolve_handoff(action: &DeepLinkAction) -> Handoff {
    let home = dirs::home_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    resolve_handoff_with(
        action,
        known_paths_from_global_config,
        |path| Path::new(path).exists(),
        &home,
    )
}

fn known_paths_from_global_config(repo: &str) -> Vec<String> {
    let Ok(paths) = crate::config::SettingsPaths::resolve() else {
        return Vec::new();
    };
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.codeness_home.join("backups");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let config = crate::config::load_global_config(&file, &defaults, &backup_dir, now_ms).config;
    crate::commands::known_paths_for_repo(&config, repo)
}

/// `handleDeepLinkUri` (`protocolHandler.ts:36-75`), minus the terminal
/// emulator: parse, resolve, re-execute. Returns the process exit code so the
/// fast path can mirror legacy's `process.exit(exitCode)`.
pub fn run(uri: &str) -> i32 {
    handle_uri_with(uri, resolve_handoff, |handoff| {
        let executable = std::env::current_exe()?;
        Command::new(executable)
            .current_dir(&handoff.cwd)
            .args(&handoff.args)
            .spawn()
            .map(|_| ())
    })
}

/// [`run`] with the resolution and launch halves injected. Parse failures never
/// call either closure and print legacy's `Deep link error: ` line.
pub fn handle_uri_with(
    uri: &str,
    resolve: impl FnOnce(&DeepLinkAction) -> Handoff,
    launch: impl FnOnce(&Handoff) -> std::io::Result<()>,
) -> i32 {
    let action = match parse_deep_link(uri) {
        Ok(action) => action,
        Err(message) => {
            eprintln!("Deep link error: {message}");
            return 1;
        }
    };
    let handoff = resolve(&action);
    match launch(&handoff) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!(
                "Deep link error: failed to launch codeness in \"{}\": {error}",
                handoff.cwd
            );
            1
        }
    }
}

/// Legacy scans `process.argv.indexOf('--handle-uri')` (`main.tsx:654-666`):
/// the flag may appear anywhere, and a missing next argv element falls through
/// to the normal CLI (where clap now reports the missing value).
pub fn handle_uri_from_argv(argv: &[String]) -> Option<i32> {
    let index = argv
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, argument)| argument.as_str() == "--handle-uri")
        .map(|(index, _)| index)?;
    let uri = argv.get(index + 1)?;
    Some(run(uri))
}

// ---------------------------------------------------------------------------
// WHATWG URL / URLSearchParams subset
// ---------------------------------------------------------------------------

struct ParsedUrl {
    hostname: String,
    query: Option<String>,
}

impl ParsedUrl {
    /// `url.searchParams.get(name)`: form-decode the name too, and the first
    /// occurrence wins.
    fn query_param(&self, name: &str) -> Option<String> {
        let query = self.query.as_deref()?;
        for part in query.split('&') {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            if form_decode(key) == name {
                return Some(form_decode(value));
            }
        }
        None
    }
}

/// `new URL(normalized)` for the non-special `claude-cli` scheme. Returns
/// `None` exactly where the legacy parser's try/catch produces "Invalid deep
/// link URL".
fn parse_url(normalized: &str) -> Option<ParsedUrl> {
    // WHATWG removes leading/trailing C0 controls and spaces, then all ASCII
    // tabs and newlines, before parsing.
    let trimmed = normalized.trim_matches(|character: char| character <= '\u{20}');
    let mut input = String::with_capacity(trimmed.len());
    for character in trimmed.chars() {
        if !matches!(character, '\t' | '\n' | '\r') {
            input.push(character);
        }
    }
    let rest = input.strip_prefix("claude-cli://")?;

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];

    let host_port = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    let hostname = parse_host(host_port)?;

    // The query ends at the fragment; a path may sit between the authority and
    // the `?`, and is otherwise ignored by the legacy parser.
    let before_fragment = match tail.find('#') {
        Some(index) => &tail[..index],
        None => tail,
    };
    let query = before_fragment
        .find('?')
        .map(|index| before_fragment[index + 1..].to_owned());

    Some(ParsedUrl { hostname, query })
}

fn parse_host(host_port: &str) -> Option<String> {
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let close = bracketed.find(']')?;
        let host = format!("[{}]", &bracketed[..close]);
        let after = &bracketed[close + 1..];
        if after.is_empty() {
            return Some(host);
        }
        let port = after.strip_prefix(':')?;
        validate_port(port)?;
        return Some(host);
    }

    let (host, port) = match host_port.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    };
    // `claude-cli://:80` is a URL-parse failure in WHATWG (`claude-cli://` is
    // fine); an empty host with an explicit port is not a valid authority.
    if host.is_empty() && port.is_some() {
        return None;
    }
    if host.chars().any(is_forbidden_host_character) {
        return None;
    }
    if let Some(port) = port {
        validate_port(port)?;
    }
    Some(host.to_owned())
}

fn validate_port(port: &str) -> Option<()> {
    if port.is_empty() {
        return Some(());
    }
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: u32 = port.parse().ok()?;
    (value <= 65535).then_some(())
}

/// The WHATWG forbidden host code points for an opaque host. `%` stays
/// literal: a non-special scheme's hostname is not percent-decoded, which is
/// why `claude-cli://op%65n` reports `"op%65n"` rather than matching `open`.
fn is_forbidden_host_character(character: char) -> bool {
    matches!(
        character,
        '\0' | '\t'
            | '\n'
            | '\r'
            | ' '
            | '#'
            | '/'
            | ':'
            | '<'
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '|'
    )
}

/// `application/x-www-form-urlencoded` parsing: `+` is a space, percent
/// escapes are decoded only when two hex digits follow, and invalid UTF-8
/// becomes U+FFFD (the WebIDL/WHATWG "replacement" decoder).
fn form_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        decoded.push(high << 4 | low);
                        index += 3;
                    }
                    _ => {
                        decoded.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `URLSearchParams` serialization (`buildDesktopDeepLink` in `commands.rs`
/// carries the same helper): `*`, `-`, `.`, `_` and alphanumerics stay bare, a
/// space becomes `+`, everything else is UTF-8 percent-encoded.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn search_param_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                encoded.push(*byte as char)
            }
            b' ' => encoded.push('+'),
            byte => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

// ---------------------------------------------------------------------------
// Legacy validation helpers
// ---------------------------------------------------------------------------

/// `containsControlChars` (`parseDeepLink.ts:36-44`): ASCII control
/// characters only. C1 controls and Unicode formatting characters are not in
/// this set (the sanitizer handles the latter).
fn contains_control_chars(value: &str) -> bool {
    value
        .chars()
        .any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
}

/// `cwd.startsWith('/') || /^[a-zA-Z]:[/\\]/.test(cwd)`
/// (`parseDeepLink.ts:114`).
fn is_absolute_cwd(cwd: &str) -> bool {
    if cwd.starts_with('/') {
        return true;
    }
    let bytes = cwd.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// `REPO_SLUG_PATTERN = /^[\w.-]+\/[\w.-]+$/` (`parseDeepLink.ts:50`): ASCII
/// word characters plus dot and hyphen, exactly one slash.
fn is_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && owner
            .bytes()
            .chain(name.bytes())
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// `String.prototype.length`: UTF-16 code units, not Unicode scalar values.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// `String.prototype.trim` whitespace set. Rust's `char::is_whitespace`
/// includes U+0085, which JS does not; this list is ECMA-262's WhiteSpace +
/// LineTerminator.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000d}'
            | '\u{0020}'
            | '\u{00a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

// ---------------------------------------------------------------------------
// partiallySanitizeUnicode (`src/utils/sanitization.ts:25-65`)
// ---------------------------------------------------------------------------

static HIDDEN_UNICODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Cf}\p{Co}\p{Cn}]").expect("hidden-Unicode character class compiles")
});

fn partially_sanitize_unicode(prompt: &str) -> Result<String, String> {
    let mut current = prompt.to_owned();
    let mut previous = String::new();
    let mut iterations = 0usize;
    while current != previous && iterations < MAX_SANITIZE_ITERATIONS {
        previous = current.clone();
        current = icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
            .normalize(&current)
            .into_owned();
        current = HIDDEN_UNICODE.replace_all(&current, "").into_owned();
        current = strip_explicit_hidden_ranges(&current);
        iterations += 1;
    }
    if iterations >= MAX_SANITIZE_ITERATIONS {
        return Err(format!(
            "Unicode sanitization reached maximum iterations ({MAX_SANITIZE_ITERATIONS}) for input: {}",
            utf16_prefix(prompt, 100)
        ));
    }
    Ok(current)
}

/// The explicit fallback ranges in `sanitization.ts:47-52`.
fn strip_explicit_hidden_ranges(value: &str) -> String {
    value
        .chars()
        .filter(|character| {
            !matches!(
                character,
                '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
                    | '\u{e000}'..='\u{f8ff}'
            )
        })
        .collect()
}

/// `prompt.slice(0, 100)` for the sanitizer's crash message. JavaScript slices
/// UTF-16 code units and may leave a lone surrogate; Rust strings cannot, so a
/// pair straddling the boundary is dropped.
fn utf16_prefix(value: &str, limit: usize) -> String {
    let mut used = 0usize;
    let mut prefix = String::new();
    for character in value.chars() {
        let width = character.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        prefix.push(character);
    }
    prefix
}






































































































































































































































 
