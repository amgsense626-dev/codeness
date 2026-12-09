//! Claude in Chrome — browser tables, native-host install, and the
//! native-messaging protocol.
//!
//! Port of `src/utils/claudeInChrome/`: `common.ts` (per-browser path and
//! registry tables, socket naming, tab-id tracking), `setupPortable.ts`
//! (extension-install detection by scanning browser profiles), `setup.ts`
//! (enablement gates, the wrapper script, the native-messaging manifest, the
//! Windows registry entries), and `mcpServer.ts` (the bridge-URL resolution and
//! the context field list).
//!
//! `chromeNativeHost.ts` is now ported in full, INCLUDING its socket server. An
//! earlier revision of this docblock claimed its framing and dispatch were
//! ported in full when neither was, and that false claim steered four rounds of
//! a merge decision (see docs/rust-rewrite/CHROME_MERGE_DECISION.md); the
//! correction is in effect as of the `chromedispatch` lane, and the `chrome-host`
//! lane added the listener below. Ported:
//! `MAX_MESSAGE_SIZE`, `send_chrome_message`, `read_chrome_frame_bytes` and the
//! `ChromeFrameRead` error cases; `ChromeMessageReader` as
//! [`ChromeMessageReader`] (the stdin framing
//! machine, including its wedge-on-bad-length behaviour); `handleMessage` as
//! [`handle_chrome_message`] with the zod-`.passthrough()` shape;
//! `handleMcpClient` as [`ChromeMcpClients`] (`connect` / `disconnect` /
//! `handle_socket_data`) for the framing, and as [`ChromeHost`]'s accept loop for
//! the real transport; `runChromeNativeHost`'s read loop as
//! [`pump_chrome_stdin`] (a pure driver) and as [`ChromeHost::run`] (the
//! start/pump/stop sequence); and `ChromeNativeHost.start` / `stop` as
//! [`ChromeHost::start`] / [`ChromeHost::stop`]. `lifecycle.rs`'s
//! `read_chrome_frame` / `write_chrome_frame` carry a [`JsValue`] rather than a
//! `serde_json::Value`.
//!
//! The listener is the side-effect half of the file, so it is the half that
//! touches the real machine: [`ChromeHost::start`] binds a Windows named pipe,
//! [`ChromeHost::run_stdio`] pumps Chrome's stdin, and
//! [`ChromeHost::stop`] releases the server. The bind is EXCLUSIVE on the first
//! instance (a second host on the same name fails, as legacy's `EADDRINUSE` did).
//! Legacy's unix-socket transport — `0700` socket dir, stale `<pid>.sock` sweep,
//! `0600` on the socket — was deleted with the non-Windows targets (round 120).
//!
//! **`--chrome-native-host` is live.** `main.rs` routes it to
//! [`block_on_chrome_native_host`] before provider configuration loads
//! (`main.rs:628-637`), so the shipped binary constructs a [`ChromeHost`] on
//! real stdin/stdout; `tests/chrome_native_host_fixture.rs` spawns that entry
//! and proves the clean-EOF exit. `--claude-in-chrome-mcp` still answers with a
//! stub string (`main.rs` `DispatchTarget::ChromeMcp`): it names the vendored
//! `@ant/claude-for-chrome-mcp` server, a different program this repo only
//! shims. The `mod tests` block proves the protocol layer and
//! `mod listener_tests` proves the listener's wire behaviour against a real
//! in-process pipe. The module's other exported surface is detection, install,
//! and status.
//! `prompt.ts` is **not** here: `skills.rs` already owns `BASE_CHROME_PROMPT`
//! (see the overlap note at the bottom of this file), and duplicating a
//! load-bearing prompt string across two modules is how they drift.
//!
//! ## Hermeticity
//!
//! Every function that would otherwise read the ambient machine — the OS, the
//! home directory, `$APPDATA`, the username, the browser profile tree, a
//! process spawn — takes that input as a parameter. Nothing in the naming,
//! framing, or dispatch code decides anything about *this* workstation, which is
//! what makes those tests meaningful on any Windows host, and what keeps
//! [`crate::docs::MIGRATION-LOOP`] rule 6 (never launch a real browser)
//! satisfiable: the launch path is a seam, so the tests assert *which* command
//! would run and never run it.
//!
//! The listener is the deliberate exception to "no ambient side effect", because
//! binding is inherently one. It is confined, not eliminated: the OS-touching
//! behaviour lives only inside [`ChromeHost::start`] / [`ChromeHost::stop`], and
//! `mod listener_tests` binds a uniquely-named per-process pipe and removes it —
//! never the real `claude-mcp-browser-bridge-<user>` name an installed host would
//! own. So a test DOES open a local listener on its own unique name (a real,
//! meaningful in-process bridge check) but touches no account state and no
//! network.
//!
//! ## What is not implemented here
//!
//! Nothing of `chromeNativeHost.ts` — the file is ported in full, framing,
//! dispatch, and listener. What is NOT here is the `@ant/claude-for-chrome-mcp`
//! vendor server behind `--claude-in-chrome-mcp` (`mcpServer.ts`), which is a
//! different program on a different transport (JSON-RPC over stdio, it binds no
//! listener itself) and whose tool behaviour lives entirely in a package this
//! repo only shims. That flag's entrypoint routes to a stub by the
//! orchestrator's decision, and this module is not its implementation.
//!
//! Re-serializing the foreign JSON those frames carry correctly needs a
//! JS-faithful value model (`serde_json::Value` flips key order, renders `-0`
//! as `-0.0`, and hard-errors on `1e400` where `JSON.stringify` yields `null`) —
//! measured, not argued, in docs/rust-rewrite/CHROME_MERGE_DECISION.md. That
//! model is the `JsValue` / `js_parse` / `js_stringify` / `js_stringify_pretty` /
//! `js_number_to_string` layer at the bottom of this file, ported from the
//! clone's `rust/claude_in_chrome.rs` (patch 0016) and pinned byte-for-byte
//! against live V8 by `js_value_layer_matches_v8_byte_for_byte`. It now has a
//! consumer — the dispatch below re-emits foreign tool_response / notification /
//! tool_request bodies through it — and the two divergences it exists to
//! prevent are each pinned by a named test,
//! `an_unmodelled_extra_key_survives_the_parse_reserialize_round_trip` and
//! `a_lone_surrogate_forwards_still_escaped_not_replaced`. Both are still
//! dormant for the CLI: no production caller reaches any of it (the entrypoint
//! wiring is owed — see the note at the top of this file).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Platform + identity inputs
// ---------------------------------------------------------------------------

/// The four values `getPlatform()` (`src/utils/platform.ts`) distinguishes,
/// reduced to what this subsystem branches on. `wsl` is deliberately separate:
/// `getAllBrowserDataPaths` treats it like linux for data paths, and
/// `openInChrome` treats it like linux for the launch, but
/// `chromeNativeHost.start` treats it like a *unix socket* host, and
/// `common.getSocketDir` uses it there too.
/// The Windows-only platform descriptor. macOS/Linux/WSL support was
/// removed (Windows-only project); every branch that distinguished them
/// is gone, and the remaining Windows behavior is what the tests pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromePlatform {
    Windows,
}

impl ChromePlatform {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
        }
    }

    pub fn current() -> Self {
        Self::Windows
    }
}

/// The seven Chromium-based browsers legacy knows about
/// (`setupPortable.ts:21-28`, mirrored in `common.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChromiumBrowser {
    Chrome,
    Brave,
    Arc,
    Chromium,
    Edge,
    Vivaldi,
    Opera,
}

impl ChromiumBrowser {
    /// The `ChromiumBrowser` union member name, used as a config/cache key and
    /// in the `[Claude in Chrome] Found {browser} profiles:` log text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Brave => "brave",
            Self::Arc => "arc",
            Self::Chromium => "chromium",
            Self::Edge => "edge",
            Self::Vivaldi => "vivaldi",
            Self::Opera => "opera",
        }
    }
}

/// `CLAUDE_IN_CHROME_MCP_SERVER_NAME` (`common.ts:12`). This is the *normalized*
/// server name, and the tool prefix `mcp__claude-in-chrome__` is built from it.
pub const CLAUDE_IN_CHROME_MCP_SERVER_NAME: &str = "claude-in-chrome";

/// `BROWSER_DETECTION_ORDER` (`common.ts:219-227`, duplicated verbatim at
/// `setupPortable.ts:38-46` — the two must stay equal, and
/// `detection_order_is_the_documented_priority` pins it). "most common first"
/// is the stated intent, so the order changes which browser wins when several
/// are installed.
pub const BROWSER_DETECTION_ORDER: [ChromiumBrowser; 7] = [
    ChromiumBrowser::Chrome,
    ChromiumBrowser::Brave,
    ChromiumBrowser::Arc,
    ChromiumBrowser::Edge,
    ChromiumBrowser::Chromium,
    ChromiumBrowser::Vivaldi,
    ChromiumBrowser::Opera,
];

/// One row of the `CHROMIUM_BROWSERS` table (`common.ts:39-216`), reduced
/// to the Windows fields this build can actually use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserConfig {
    pub browser: ChromiumBrowser,
    /// `config.name` — the human label used in `[Claude in Chrome] Detected
    /// browser: {name}`.
    pub display_name: &'static str,
    pub windows_data_path: &'static [&'static str],
    pub windows_registry_key: &'static str,
    /// Opera reads `AppData\Roaming`; every other browser reads `Local`.
    pub windows_use_roaming: bool,
}

/// The whole table, in `BROWSER_DETECTION_ORDER`.
///
/// Legacy's `Record` key-insertion order is NOT the same list:
/// `.tmp-vim-probe/chrome-oracle.ts` prints
/// `Object.keys(CHROMIUM_BROWSERS)` as
/// `chrome, brave, arc, chromium, edge, vivaldi, opera` while
/// `BROWSER_DETECTION_ORDER` is `..., arc, edge, chromium, ...` — the two
/// disagree at slot 4. Nothing in `src/` reads the record's key order (no
/// `Object.keys`/`entries`/`for..in` over `CHROMIUM_BROWSERS`; every consumer
/// — `getAllBrowserDataPaths`, `getAllNativeMessagingHostsDirs`,
/// `getAllWindowsRegistryKeys`, `detectAvailableBrowser`, `openInChrome` —
/// indexes it by id while walking `BROWSER_DETECTION_ORDER`), so key order is
/// unobservable behaviour. Here the table is an ordered `Vec`, so it is stored
/// in the order that IS observable: detection order, which makes
/// `CHROMIUM_BROWSERS.iter().zip(BROWSER_DETECTION_ORDER)` valid.
pub const CHROMIUM_BROWSERS: [BrowserConfig; 7] = [
    BrowserConfig {
        browser: ChromiumBrowser::Chrome,
        display_name: "Google Chrome",
        windows_data_path: &["Google", "Chrome", "User Data"],
        windows_registry_key: "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Brave,
        display_name: "Brave",
        windows_data_path: &["BraveSoftware", "Brave-Browser", "User Data"],
        windows_registry_key: "HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Arc,
        display_name: "Arc",
        windows_data_path: &["Arc", "User Data"],
        windows_registry_key: "HKCU\\Software\\ArcBrowser\\Arc\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Edge,
        display_name: "Microsoft Edge",
        windows_data_path: &["Microsoft", "Edge", "User Data"],
        windows_registry_key: "HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Chromium,
        display_name: "Chromium",
        windows_data_path: &["Chromium", "User Data"],
        windows_registry_key: "HKCU\\Software\\Chromium\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Vivaldi,
        display_name: "Vivaldi",
        windows_data_path: &["Vivaldi", "User Data"],
        windows_registry_key: "HKCU\\Software\\Vivaldi\\NativeMessagingHosts",
        windows_use_roaming: false,
    },
    BrowserConfig {
        browser: ChromiumBrowser::Opera,
        display_name: "Opera",
        windows_data_path: &["Opera Software", "Opera Stable"],
        windows_registry_key: "HKCU\\Software\\Opera Software\\Opera Stable\\NativeMessagingHosts",
        windows_use_roaming: true,
    },
];

/// Row lookup, in declaration order so a missing row is a code bug rather than
/// a silent default.
pub fn browser_config(browser: ChromiumBrowser) -> BrowserConfig {
    CHROMIUM_BROWSERS
        .into_iter()
        .find(|row| row.browser == browser)
        .expect("CHROMIUM_BROWSERS covers every ChromiumBrowser")
}

// ---------------------------------------------------------------------------
// Path construction
// ---------------------------------------------------------------------------

/// Join `base` with the legacy segment list using the platform's separator.
///
/// Empty segment lists yield `None` rather than the bare base: `common.ts`
/// guards every caller with `dataPath.length > 0` /
/// `nativeMessagingPath.length > 0`, and returning `Some(base)` would make the
/// Arc-on-linux row contribute the home directory as a "browser data path",
/// which the extension scan would then walk.
fn join_segments(base: &Path, segments: &[&str]) -> Option<PathBuf> {
    if segments.is_empty() {
        return None;
    }
    Some(
        segments
            .iter()
            .fold(base.to_path_buf(), |acc, part| acc.join(part)),
    )
}

/// `getAllBrowserDataPaths`' Windows arm: the base is
/// `AppData\Roaming` for Opera and `AppData\Local` for everyone else.
pub fn all_browser_data_paths(
    _platform: ChromePlatform,
    home: &Path,
) -> Vec<(ChromiumBrowser, PathBuf)> {
    let mut paths = Vec::new();
    for browser in BROWSER_DETECTION_ORDER {
        let config = browser_config(browser);
        if let Some(path) = windows_data_base(home, config) {
            paths.push((browser, path));
        }
    }
    paths
}

/// The Windows arm of `getAllBrowserDataPaths`, split out because
/// `getAllBrowserDataPathsPortable` and `detectAvailableBrowser` rebuild the
/// same base-with-fallback expression independently.
fn windows_data_base(home: &Path, config: BrowserConfig) -> Option<PathBuf> {
    if config.windows_data_path.is_empty() {
        return None;
    }
    let app_data = windows_app_data_base(home, config.windows_use_roaming);
    join_segments(&app_data, config.windows_data_path)
}

/// `join(home, 'AppData', config.windows.useRoaming ? 'Roaming' : 'Local')`.
fn windows_app_data_base(home: &Path, use_roaming: bool) -> PathBuf {
    home.join("AppData")
        .join(if use_roaming { "Roaming" } else { "Local" })
}

/// `getAllNativeMessagingHostsDirs` (`common.ts:280-317`).
///
/// On Windows this pushes NOTHING — Windows resolves hosts through the
/// registry, so the manifest goes to a single location chosen by
/// `getNativeMessagingHostsDirs` in `setup.ts` instead.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn all_native_messaging_hosts_dirs(
    _platform: ChromePlatform,
    _home: &Path,
) -> Vec<(ChromiumBrowser, PathBuf)> {
    Vec::new()
}

/// `getAllWindowsRegistryKeys` (`common.ts:322-339`).
///
/// Note this function does NOT check the platform — it reads the table and
/// returns every non-empty key, which is all seven. It is called from
/// `registerWindowsNativeHosts`, which the caller only reaches on Windows.
pub fn all_windows_registry_keys() -> Vec<(ChromiumBrowser, &'static str)> {
    BROWSER_DETECTION_ORDER
        .into_iter()
        .map(browser_config)
        .filter(|config| !config.windows_registry_key.is_empty())
        .map(|config| (config.browser, config.windows_registry_key))
        .collect()
}

// ---------------------------------------------------------------------------
// setupPortable.ts — extension detection
// ---------------------------------------------------------------------------

/// `CHROME_EXTENSION_URL` (`setupPortable.ts:6`), also what
/// `mcpServer.ts:24` calls `EXTENSION_DOWNLOAD_URL`. Same string, two names.
pub const CHROME_EXTENSION_URL: &str = "https://claude.ai/chrome";

/// `PROD_EXTENSION_ID` (`setupPortable.ts:9`).
pub const PROD_EXTENSION_ID: &str = "fcoeoabgfenejglbffodgkkbkcdhcgfn";
/// `DEV_EXTENSION_ID` (`setupPortable.ts:11`).
pub const DEV_EXTENSION_ID: &str = "dihbgbndebgnbjfmelmegjepbnkhlgni";
/// `ANT_EXTENSION_ID` (`setupPortable.ts:12`).
pub const ANT_EXTENSION_ID: &str = "dngcpimnedloihjnnfngkgjoidhnaolf";

/// `getExtensionIds` (`setupPortable.ts:14-18`): ant builds additionally accept
/// the dev and ant extension IDs.
pub fn extension_ids(is_ant: bool) -> Vec<&'static str> {
    if is_ant {
        vec![PROD_EXTENSION_ID, DEV_EXTENSION_ID, ANT_EXTENSION_ID]
    } else {
        vec![PROD_EXTENSION_ID]
    }
}

/// `detectAvailableBrowser`'s macOS probe (`common.ts:352-367`): the
/// `/Applications/{appName}.app` **directory** must exist. Pure predicate so
/// the filesystem check stays at one call site.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn macos_app_path(app_name: &str) -> PathBuf {
    Path::new("/Applications").join(format!("{app_name}.app"))
}

/// The scan outcome (`setupPortable.ts:150-153`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionScan {
    pub is_installed: bool,
    pub browser: Option<ChromiumBrowser>,
}

/// Profile-directory filter (`setupPortable.ts:175-180`): exactly `Default` or
/// a name starting with `"Profile "`.
///
/// The trailing space is load-bearing: a directory named `ProfileX` is NOT a
/// Chrome profile, and `Profiles` (a real thing in newer Chromium user dirs)
/// is excluded by it too.
pub fn is_browser_profile_dir(name: &str) -> bool {
    name == "Default" || name.starts_with("Profile ")
}

/// The outcome of one directory probe, in the three states legacy distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeResult<T> {
    /// Directory exists and is readable; here are its entries.
    Found(T),
    /// ENOENT/EACCES/ENOTDIR-class: "not installed here", keep scanning.
    Inaccessible,
    /// Some other I/O error. The browser-root probe re-throws this, which
    /// aborts the whole scan; the extension probe swallows it.
    Failed(String),
}

/// `detectExtensionInstallationPortable` (`setupPortable.ts:147-213`), over
/// injected directory listings.
///
/// Two probes are injected because legacy treats their failures differently:
/// the browser-root listing distinguishes an inaccessible path (`continue` to
/// the next browser) from any other error (re-throw, aborting the whole scan) —
/// `isFsInaccessible(e) ? continue : throw` at `:170-172` — while the extension
/// probe swallows everything (`catch { continue }` at `:203-205`). That
/// asymmetry is why `ProbeResult` has three arms rather than being an `Option`.
///
/// The first match wins and short-circuits, in `browser_paths` order and, within
/// a browser, in profile order then extension-id order (`:189-207`). The
/// extension-id loop is INSIDE the profile loop, so for one profile all three
/// ant ids are tried before the next profile begins.
pub fn detect_extension_installation(
    browser_paths: &[(ChromiumBrowser, PathBuf)],
    mut list_profiles: impl FnMut(&Path) -> ProbeResult<Vec<String>>,
    mut list_extensions: impl FnMut(&Path) -> ProbeResult<()>,
    is_ant: bool,
) -> Result<ExtensionScan, String> {
    if browser_paths.is_empty() {
        return Ok(ExtensionScan {
            is_installed: false,
            browser: None,
        });
    }
    let ids = extension_ids(is_ant);
    for (browser, base) in browser_paths {
        let entries = match list_profiles(base) {
            ProbeResult::Found(entries) => entries,
            ProbeResult::Inaccessible => continue,
            ProbeResult::Failed(error) => return Err(error),
        };
        // `readdir({withFileTypes:true}).filter(isDirectory)` is narrowed by
        // the caller. Order is preserved exactly as delivered: legacy maps the
        // entries straight into `profileDirs` with no sort, so the scan order —
        // and therefore WHICH profile is reported as the install site — is the
        // operating system's directory order.
        let profile_dirs: Vec<String> = entries
            .into_iter()
            .filter(|name| is_browser_profile_dir(name))
            .collect();
        for profile in profile_dirs {
            for extension_id in &ids {
                let path = legacy_join(base, &[&profile, "Extensions", extension_id]);
                match list_extensions(&path) {
                    ProbeResult::Found(()) => {
                        return Ok(ExtensionScan {
                            is_installed: true,
                            browser: Some(*browser),
                        });
                    }
                    // `catch {}` at :203-205 - every failure mode is "not here".
                    _ => continue,
                }
            }
        }
    }
    Ok(ExtensionScan {
        is_installed: false,
        browser: None,
    })
}

/// `isChromeExtensionInstalledPortable` (`setupPortable.ts:218-224`) — the
/// boolean projection of the scan. An aborted scan is `false`, matching the
/// rejection the caller at `setup.ts:399` would surface as a rejected promise;
/// `isChromeExtensionInstalled` never catches it, so a hard I/O failure means
/// "not installed" for every consumer downstream (`shouldAutoEnable` etc.).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_chrome_extension_installed_portable(
    browser_paths: &[(ChromiumBrowser, PathBuf)],
    list_profiles: impl FnMut(&Path) -> ProbeResult<Vec<String>>,
    list_extensions: impl FnMut(&Path) -> ProbeResult<()>,
    is_ant: bool,
) -> bool {
    detect_extension_installation(browser_paths, list_profiles, list_extensions, is_ant)
        .is_ok_and(|scan| scan.is_installed)
}

/// `join(browserBasePath, profile, 'Extensions', extensionId)` — the four-segment
/// join at `setupPortable.ts:191-196`.
///
/// Not `Path::join`, which follows the *host* separator. Node's plain `join` also
/// follows the host, but the host it runs on is the host that produced
/// `browserBasePath`, and the two never disagree: on a POSIX host the base is
/// `/home/…` and `join` is posix; on win32 the base is `C:\Users\…\AppData\…`
/// from the win32 arm of `getAllBrowserDataPathsPortable` and `join` is win32.
/// So the separator is a property of the base, and picking it that way
/// reproduces legacy's string on both. `.tmp-vim-probe/chrome-join-oracle.ts`
/// pins the difference that makes this necessary — for base `/chrome` on this
/// win32 host, `win32.join` gives `\chrome\Profile 1\Extensions\<id>` while
/// `posix.join` (the value legacy holds on the host where `/chrome` occurs)
/// gives `/chrome/Profile 1/Extensions/<id>`. `std::fs::read_dir` accepts either,
/// so this is about matching the bytes handed to the injected seam.
fn legacy_join(base: &Path, segments: &[&str]) -> PathBuf {
    let rendered = base.to_string_lossy();
    let separator = if rendered.contains('\\') { '\\' } else { '/' };
    let mut path = String::with_capacity(rendered.len() + 32);
    path.push_str(&rendered);
    for segment in segments {
        if !path.ends_with(separator) {
            path.push(separator);
        }
        path.push_str(segment);
    }
    PathBuf::from(path)
}

/// The on-disk profile probe used in production: lists real directories and
/// classifies errors the way `isFsInaccessible` does — NotFound,
/// PermissionDenied and NotADirectory are skippable, anything else aborts.
///
/// Non-directory entries are filtered here because that is where the
/// `withFileTypes` + `isDirectory()` pair at `setupPortable.ts:166-178` lives.
pub fn list_directory_entries(path: &Path) -> ProbeResult<Vec<String>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return classify_io_error(&error),
    };
    let mut names = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => {
                let is_dir = entry
                    .file_type()
                    .map(|file_type| file_type.is_dir())
                    .unwrap_or(false);
                if is_dir {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            Err(error) => return classify_io_error(&error),
        }
    }
    ProbeResult::Found(names)
}

fn classify_io_error(error: &std::io::Error) -> ProbeResult<Vec<String>> {
    if is_inaccessible(error) {
        ProbeResult::Inaccessible
    } else {
        ProbeResult::Failed(error.to_string())
    }
}

/// `isFsInaccessible` (`src/utils/errors.ts`), for the error classes this scan
/// can meaningfully ignore.
fn is_inaccessible(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::NotADirectory
    )
}

/// `listExtensions` arm: the extension-id directory merely has to exist and be
/// listable (`await readdir(extensionPath)` at `:199`), and EVERY failure is
/// swallowed — so this collapses `Failed` to `Inaccessible` deliberately.
pub fn list_extension_dir(path: &Path) -> ProbeResult<()> {
    match std::fs::read_dir(path) {
        Ok(_) => ProbeResult::Found(()),
        Err(error) if is_inaccessible(&error) => ProbeResult::Inaccessible,
        // Legacy's inner catch has no re-throw, so a hard error here still means
        // "keep looking".
        Err(_) => ProbeResult::Inaccessible,
    }
}

// ---------------------------------------------------------------------------
// common.ts — MCP name, tab tracking, socket naming
// ---------------------------------------------------------------------------

/// `isClaudeInChromeMCPServer` (`common.ts:411-413`).
///
/// Compares the NORMALIZED name, so a config whose server key is
/// `claude in chrome` or `claude.in.chrome` also matches — `normalizeNameForMCP`
/// maps every non-`[a-zA-Z0-9_-]` character to `_`, and here that can only
/// produce something that still fails the equality. The real reason to normalize
/// is that callers pass the name in already-configured form, which may carry
/// spaces. Uses `mcp`'s locked implementation, not a copy: the naming contract
/// is one of the runbook's "previously mis-implemented" list items.
pub fn is_claude_in_chrome_mcp_server(name: &str) -> bool {
    crate::mcp::normalize_name_for_mcp(name) == CLAUDE_IN_CHROME_MCP_SERVER_NAME
}

/// `MAX_TRACKED_TABS` (`common.ts:415`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_TRACKED_TABS: usize = 200;

/// The tab-id set (`common.ts:416-427`).
///
/// The eviction policy is all-or-nothing: at the cap, tracking a NEW id clears
/// the whole set first (`:419-421`), so a session that opens 200+ tabs loses
/// knowledge of its own earlier tabs. Re-adding an id already present does NOT
/// clear — the `&& !trackedTabIds.has(tabId)` guard is what makes that true, and
/// it is why the cap is not a hard rejection of a long session.
#[derive(Debug, Default, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TrackedTabs {
    ids: HashSet<i64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TrackedTabs {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn track(&mut self, tab_id: i64) {
        if self.ids.len() >= MAX_TRACKED_TABS && !self.ids.contains(&tab_id) {
            self.ids.clear();
        }
        self.ids.insert(tab_id);
    }

    pub fn is_tracked(&self, tab_id: i64) -> bool {
        self.ids.contains(&tab_id)
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
}

/// The Windows named-pipe prefix (`common.ts:483`). Note the doubled backslashes
/// are literal: JS `` `\\\\.\\pipe\\${name}` `` is the 4-char prefix
/// `\\.\pipe\`.
pub fn windows_pipe_path(name: &str) -> String {
    format!("\\\\.\\pipe\\{name}")
}

/// `getSecureSocketPath` (`common.ts:481-486`): the Windows named pipe.
pub fn secure_socket_path(_platform: ChromePlatform, username: &str, _pid: u32) -> String {
    windows_pipe_path(&socket_name(username))
}

/// `getSocketName` (`common.ts:529-532`). The comment there is a contract with
/// an external package: "This must match the one used in the Claude in Chrome
/// MCP".
pub fn socket_name(username: &str) -> String {
    format!("claude-mcp-browser-bridge-{username}")
}

/// `getAllSocketPaths` (`common.ts:492-527`): Windows returns exactly one
/// entry — the pipe name, which carries no PID, so a second Claude process
/// opens the SAME pipe. The unix `<dir>/<pid>.sock` arm, its `/tmp` template and
/// the POSIX re-spelling helper were deleted with the non-Windows targets
/// (round 120); `socket_dir` was their only consumer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn all_socket_paths(
    _platform: ChromePlatform,
    username: &str,
    _tmpdir: &Path,
    _dir_entries: Option<Vec<String>>,
) -> Vec<String> {
    vec![windows_pipe_path(&socket_name(username))]
}

// ---------------------------------------------------------------------------
// common.ts / setupPortable.ts — browser launch through a seam
// ---------------------------------------------------------------------------

/// The `(program, args)` pair `openInChrome` would spawn (`common.ts:429-469`).
///
/// Returned as a choice rather than executed: the migration loop forbids
/// launching a real browser from a test, and legacy's own behaviour is a plain
/// spawn whose exit code is the only signal. The Windows shape is the one worth
/// reading — `rundll32 url,OpenURL {url}` is chosen specifically to avoid
/// `cmd.exe` metacharacter problems in URLs containing `& | > <` (the comment at
/// `:452`), which is why it is NOT `cmd /C start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// The Windows `(program, args)` pair `openInChrome` would spawn
/// (`common.ts:429-469`): `rundll32 url,OpenURL {url}` avoids `cmd.exe`
/// metacharacters in URLs containing `& | > <`, per the legacy comment.
pub fn open_in_chrome_command(
    _platform: ChromePlatform,
    _browser: ChromiumBrowser,
    url: &str,
) -> Vec<LaunchCommand> {
    vec![LaunchCommand {
        program: "rundll32".into(),
        args: vec!["url,OpenURL".into(), url.into()],
    }]
}

/// Run the chosen command list, returning the first zero exit code —
/// `openInChrome`'s loop-and-early-return (`common.ts:456-465`).
///
/// `spawn` is injected so no test can launch anything. The mac/windows arms have
/// exactly one candidate, so their result is that one exit code.
pub fn open_in_chrome(
    platform: ChromePlatform,
    browser: Option<ChromiumBrowser>,
    url: &str,
    mut spawn: impl FnMut(&LaunchCommand) -> i32,
) -> bool {
    let Some(browser) = browser else {
        // `[Claude in Chrome] No compatible browser found`
        return false;
    };
    let commands = open_in_chrome_command(platform, browser, url);
    if commands.is_empty() {
        return false;
    }
    commands.iter().map(&mut spawn).any(|code| code == 0)
}

/// The extension-id columns of the manifest's `allowed_origins`
/// (`setup.ts:204-212`). Order is prod-then-dev-then-ant, and each carries the
/// trailing slash the Chrome native-messaging spec requires.
pub fn allowed_origins(is_ant: bool) -> Vec<String> {
    let mut origins = vec![format!("chrome-extension://{PROD_EXTENSION_ID}/")];
    if is_ant {
        origins.push(format!("chrome-extension://{DEV_EXTENSION_ID}/"));
        origins.push(format!("chrome-extension://{ANT_EXTENSION_ID}/"));
    }
    origins
}

// ---------------------------------------------------------------------------
// setup.ts — native-host manifest, Windows registry, and reconnect
// ---------------------------------------------------------------------------
//
// The install leaf of `setupClaudeInChrome` (`setup.ts:91-171`). The enablement
// gates, wrapper script, and setup composition below it are ported in the
// section after the live installer; `setup_claude_in_chrome_live` is the caller
// that closes r135's "no live caller" residual. Its two live callers are
// `/chrome` (`commands.rs::chrome_text`) and the `--chrome`/auto-enable startup
// hook (`main.rs::chrome_startup`).

/// `CHROME_EXTENSION_RECONNECT_URL` (`setup.ts:34`).
pub const CHROME_EXTENSION_RECONNECT_URL: &str = "https://clau.de/chrome/reconnect";

/// `NATIVE_HOST_IDENTIFIER` (`setup.ts:36`).
pub const NATIVE_HOST_IDENTIFIER: &str = "com.anthropic.claude_code_browser_extension";

/// `NATIVE_HOST_MANIFEST_NAME` (`setup.ts:37`).
pub const NATIVE_HOST_MANIFEST_NAME: &str = "com.anthropic.claude_code_browser_extension.json";

/// The manifest `description` (`setup.ts:201`).
pub const NATIVE_HOST_MANIFEST_DESCRIPTION: &str = "Claude Code Browser Extension Native Host";

/// `getNativeMessagingHostsDirs()`'s Windows arm (`setup.ts:177-189`).
///
/// Windows has ONE manifest directory for all seven browsers; every registry
/// entry points at the manifest inside it. `app_data` is `process.env.APPDATA`
/// and the fallback is `join(homedir(), 'AppData', 'Local')` — not `Roaming` —
/// because that is the literal at `setup.ts:183`. An empty `APPDATA` is falsy
/// in JS, so callers pass `None` for both "unset" and "empty".
pub fn windows_native_host_manifest_dir(app_data: Option<&Path>, home: &Path) -> PathBuf {
    let base = match app_data {
        Some(app_data) => app_data.to_path_buf(),
        None => windows_app_data_base(home, false),
    };
    base.join("Claude Code").join("ChromeNativeHost")
}

/// `jsonStringify(manifest, null, 2)` (`setup.ts:199-215`).
///
/// Key order is the object literal order. [`js_stringify_pretty`] exists
/// precisely because the bytes must match `JSON.stringify`: two-space indent,
/// no trailing newline, `\\` for every Windows path separator, and the
/// `allowed_origins` array expanded one entry per line.
pub fn chrome_native_host_manifest(manifest_binary_path: &str, is_ant: bool) -> String {
    let origins = allowed_origins(is_ant)
        .into_iter()
        .map(|origin| JsValue::string(&origin))
        .collect();
    let manifest = JsValue::Object(vec![
        (js_key("name"), JsValue::string(NATIVE_HOST_IDENTIFIER)),
        (
            js_key("description"),
            JsValue::string(NATIVE_HOST_MANIFEST_DESCRIPTION),
        ),
        (js_key("path"), JsValue::string(manifest_binary_path)),
        (js_key("type"), JsValue::string("stdio")),
        (js_key("allowed_origins"), JsValue::Array(origins)),
    ]);
    js_stringify_pretty(&manifest, 2)
}

fn js_key(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// One `execFileNoThrowWithCwd` call. `program` is the literal legacy passes,
/// `"reg"`; `args` is the array at `setup.ts:278-286`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryCommand {
    pub program: &'static str,
    pub args: Vec<String>,
}

/// `registerWindowsNativeHosts`'s command list (`setup.ts:271-299`), in
/// `getAllWindowsRegistryKeys()` order (detection order).
pub fn windows_native_host_registry_commands(
    manifest_path: &Path,
) -> Vec<(ChromiumBrowser, RegistryCommand)> {
    let manifest_path = manifest_path.to_string_lossy().into_owned();
    all_windows_registry_keys()
        .into_iter()
        .map(|(browser, key)| {
            (
                browser,
                RegistryCommand {
                    program: "reg",
                    args: vec![
                        "add".to_owned(),
                        format!("{key}\\{NATIVE_HOST_IDENTIFIER}"),
                        "/ve".to_owned(),
                        "/t".to_owned(),
                        "REG_SZ".to_owned(),
                        "/d".to_owned(),
                        manifest_path.clone(),
                        "/f".to_owned(),
                    ],
                },
            )
        })
        .collect()
}

/// `execFileNoThrowWithCwd`'s `{code, stderr}` slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryCommandResult {
    pub code: i32,
    pub stderr: String,
}

/// The `reg add` seam. [`LiveNativeHostRegistry`] runs a real process; tests
/// record the calls and never touch HKCU.
pub trait NativeHostRegistry {
    fn run(&mut self, command: &RegistryCommand) -> RegistryCommandResult;
}

/// The `readFile` / `mkdir` / `writeFile` seam (`setup.ts:219-243`).
pub trait NativeHostManifestFs {
    /// `readFile(path, 'utf-8').catch(() => null)` — every failure is "no
    /// existing manifest", including a permission error.
    fn read_to_string(&mut self, path: &Path) -> Option<String>;
    fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()>;
    fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()>;
}

/// The `isChromeExtensionInstalled()` + `openInChrome()` seam
/// (`setup.ts:251-265`). Both methods are reached only when a manifest changed.
pub trait NativeHostReconnect {
    fn extension_installed(&mut self) -> bool;
    fn open_reconnect(&mut self, url: &str);
}

/// The ambient inputs `setup.ts` reads at call time.
#[derive(Debug, Clone, Copy)]
pub struct NativeHostInstallOptions<'a> {
    /// `process.env.APPDATA`; `None` covers unset and empty.
    pub app_data: Option<&'a Path>,
    pub home: &'a Path,
    /// `process.env.USER_TYPE === 'ant'`.
    pub is_ant: bool,
}

/// What the installer did, for callers and tests. `manifest_updated` is
/// `anyManifestUpdated` in legacy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeHostInstallOutcome {
    pub manifest_path: PathBuf,
    pub manifest_updated: bool,
}

/// `installChromeNativeHostManifest` (`setup.ts:191-266`), with every side
/// effect injected.
///
/// Sequence, including the parts that are easy to lose:
/// 1. Read the manifest. Byte-equal content skips the write entirely.
/// 2. Otherwise `mkdir -p` then write. A failure in either is logged at the
///    SAME message and does not abort: the browser might not be installed.
/// 3. Register all seven browsers regardless of whether the write succeeded,
///    because legacy calls `registerWindowsNativeHosts` unconditionally.
/// 4. Only when a manifest was written, consult the extension probe; if it is
///    installed, open the reconnect page.
///
/// The returned path is the manifest path even when the write failed, which is
/// what the registry entries point at.
pub fn install_chrome_native_host_manifest_with(
    manifest_binary_path: &str,
    options: NativeHostInstallOptions<'_>,
    fs: &mut dyn NativeHostManifestFs,
    registry: &mut dyn NativeHostRegistry,
    reconnect: &mut dyn NativeHostReconnect,
    log: &mut dyn FnMut(&str),
) -> NativeHostInstallOutcome {
    let manifest_dir = windows_native_host_manifest_dir(options.app_data, options.home);
    let manifest_path = manifest_dir.join(NATIVE_HOST_MANIFEST_NAME);
    let manifest_content = chrome_native_host_manifest(manifest_binary_path, options.is_ant);

    let mut manifest_updated = false;
    if fs.read_to_string(&manifest_path).as_deref() != Some(manifest_content.as_str()) {
        match fs
            .create_dir_all(&manifest_dir)
            .and_then(|()| fs.write(&manifest_path, &manifest_content))
        {
            Ok(()) => {
                log(&format!(
                    "[Claude in Chrome] Installed native host manifest at: {}",
                    manifest_path.display()
                ));
                manifest_updated = true;
            }
            Err(error) => log(&format!(
                "[Claude in Chrome] Failed to install manifest at {}: {error}",
                manifest_path.display()
            )),
        }
    }

    for (browser, command) in windows_native_host_registry_commands(&manifest_path) {
        let result = registry.run(&command);
        if result.code == 0 {
            log(&format!(
                "[Claude in Chrome] Registered native host for {} in Windows registry: {}",
                browser.as_str(),
                command.args[1]
            ));
        } else {
            log(&format!(
                "[Claude in Chrome] Failed to register native host for {} in Windows registry: {}",
                browser.as_str(),
                result.stderr
            ));
        }
    }

    if manifest_updated {
        if reconnect.extension_installed() {
            log(
                "[Claude in Chrome] First-time install detected, opening reconnect page in browser",
            );
            reconnect.open_reconnect(CHROME_EXTENSION_RECONNECT_URL);
        } else {
            log(
                "[Claude in Chrome] First-time install detected, but extension not installed, skipping reconnect",
            );
        }
    }

    NativeHostInstallOutcome {
        manifest_path,
        manifest_updated,
    }
}

/// `detectAvailableBrowser()`'s Windows arm (`common.ts:343-402`): the first
/// browser in detection order whose data directory exists. Used only to pick
/// the reconnect launch target.
pub fn detect_available_browser(
    browser_paths: &[(ChromiumBrowser, PathBuf)],
    mut is_dir: impl FnMut(&Path) -> bool,
) -> Option<ChromiumBrowser> {
    browser_paths
        .iter()
        .find(|(_, path)| is_dir(path))
        .map(|(browser, _)| *browser)
}

/// Production [`NativeHostManifestFs`] over `std::fs`.
pub struct LiveNativeHostManifestFs;

impl NativeHostManifestFs for LiveNativeHostManifestFs {
    fn read_to_string(&mut self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()> {
        std::fs::write(path, content)
    }
}

/// Production [`NativeHostRegistry`] over `reg add`.
pub struct LiveNativeHostRegistry;

impl NativeHostRegistry for LiveNativeHostRegistry {
    fn run(&mut self, command: &RegistryCommand) -> RegistryCommandResult {
        match std::process::Command::new(command.program)
            .args(&command.args)
            .output()
        {
            Ok(output) => RegistryCommandResult {
                code: output.status.code().unwrap_or(1),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            // `execFileNoThrowWithCwd`'s catch resolves `{code: 1, stderr: ''}`.
            Err(_) => RegistryCommandResult {
                code: 1,
                stderr: String::new(),
            },
        }
    }
}

/// Production [`NativeHostReconnect`]: a real extension scan and a real
/// `rundll32` launch. Only [`install_chrome_native_host_manifest`] constructs
/// it, so tests cannot reach either side effect.
pub struct LiveNativeHostReconnect {
    pub is_ant: bool,
}

impl NativeHostReconnect for LiveNativeHostReconnect {
    fn extension_installed(&mut self) -> bool {
        live_chrome_scan(self.is_ant).is_some_and(|scan| scan.is_installed)
    }

    fn open_reconnect(&mut self, url: &str) {
        let Some(home) = crate::config::home_dir() else {
            return;
        };
        let paths = all_browser_data_paths(ChromePlatform::current(), &home);
        let browser = detect_available_browser(&paths, |path| path.is_dir());
        let _ = open_in_chrome(ChromePlatform::current(), browser, url, |command| {
            std::process::Command::new(&command.program)
                .args(&command.args)
                .status()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(1)
        });
    }
}

/// `isChromeExtensionInstalled()`'s scan (`setup.ts:391-400`). A hard I/O
/// failure aborts the scan; legacy surfaces that as a rejected promise the
/// install caller never catches, which means no reconnect. `None` is the same
/// outcome for this synchronous caller.
fn live_chrome_scan(is_ant: bool) -> Option<ExtensionScan> {
    let home = crate::config::home_dir()?;
    let paths = all_browser_data_paths(ChromePlatform::current(), &home);
    detect_extension_installation(&paths, list_directory_entries, list_extension_dir, is_ant).ok()
}

/// `installChromeNativeHostManifest` (`setup.ts:191-266`) against the live
/// machine: `%APPDATA%` / `USER_TYPE`, the real filesystem, `reg add`, a real
/// extension scan, and `rundll32`.
///
/// Legacy reaches the installer from `setupClaudeInChrome` (`setup.ts:91-171`),
/// called at `main.tsx:1537-1574` under `shouldEnableClaudeInChrome` /
/// `shouldAutoEnableClaudeInChrome`. Its live callers here are
/// [`setup_claude_in_chrome_live`]'s two call sites: `/chrome` and the startup
/// hook in `main.rs`.
pub fn install_chrome_native_host_manifest(manifest_binary_path: &str) -> NativeHostInstallOutcome {
    let home = crate::config::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let app_data = std::env::var_os("APPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let is_ant = std::env::var("USER_TYPE").is_ok_and(|value| value == "ant");
    install_chrome_native_host_manifest_with(
        manifest_binary_path,
        NativeHostInstallOptions {
            app_data: app_data.as_deref(),
            home: &home,
            is_ant,
        },
        &mut LiveNativeHostManifestFs,
        &mut LiveNativeHostRegistry,
        &mut LiveNativeHostReconnect { is_ant },
        &mut |message| crate::log_debug(message),
    )
}

// ---------------------------------------------------------------------------
// setup.ts — enable gates, wrapper script, and setup composition
// ---------------------------------------------------------------------------
//
// `setupClaudeInChrome` (`setup.ts:91-171`) is the caller the r135 installer
// lacked. This build is the bundled native binary, so only legacy's
// `isNativeBuild` arm is ported: the wrapper invokes
// `<current exe> --chrome-native-host`, and the advertised MCP entry invokes
// `<current exe> --claude-in-chrome-mcp`. Legacy's non-native `cli.js` arm
// (`setup.ts:137-170`) has no counterpart in a single-binary CLI.
//
// Legacy runs the composition once at startup (`src/main.tsx:1537-1574`); this
// CLI reaches the same composition from the startup hook in `main.rs` (both
// enable arms) and from `/chrome` (`commands.rs::chrome_text`). Every side
// effect is injected, so the tests below can prove the sequence without
// touching HKCU, the real configuration home, a browser, or `reg.exe`.

/// `CLAUDE_CODE_ENABLE_CFC` (`setup.ts:54-59`).
pub const CHROME_ENABLE_ENV: &str = "CLAUDE_CODE_ENABLE_CFC";

/// `BROWSER_TOOLS` (`setup.ts:97-99`), measured from the linked shim package
/// (`shims/ant-claude-for-chrome-mcp/index.ts:18-96`: 17 entries) in its array
/// order. That shim is what `@ant/claude-for-chrome-mcp` resolves to in this
/// restored tree, so the allowed-tool order matches what legacy's own
/// `setupClaudeInChrome` would produce here.
pub const CHROME_BROWSER_TOOL_NAMES: [&str; 17] = [
    "navigate",
    "read_page",
    "get_page_text",
    "find",
    "form_input",
    "computer",
    "javascript_tool",
    "tabs_context_mcp",
    "tabs_create_mcp",
    "resize_window",
    "upload_image",
    "read_console_messages",
    "read_network_requests",
    "shortcuts_list",
    "shortcuts_execute",
    "gif_creator",
    "update_plan",
];

/// `BROWSER_TOOLS.map(tool => \`mcp__claude-in-chrome__${tool.name}\`)`
/// (`setup.ts:97-99`).
pub fn chrome_allowed_tools() -> Vec<String> {
    CHROME_BROWSER_TOOL_NAMES
        .iter()
        .map(|name| format!("mcp__{CLAUDE_IN_CHROME_MCP_SERVER_NAME}__{name}"))
        .collect()
}

/// `getChromeSystemPrompt()` (`setup.ts:135`, `prompt.ts:68-70`), which returns
/// `BASE_CHROME_PROMPT` verbatim. `skills.rs` already carries that exact text
/// for the bundled `claude-in-chrome` skill, so the setup returns the same
/// constant rather than a second copy.
pub fn chrome_system_prompt() -> &'static str {
    crate::skills::BASE_CHROME_PROMPT
}

/// `shouldEnableClaudeInChrome` (`setup.ts:39-68`), in legacy's order.
///
/// `chrome_flag` is `getChromeFlagOverride()`: `Some(true)` for `--chrome`,
/// `Some(false)` for `--no-chrome`, `None` when neither was passed. `env` is
/// `process.env` (injected), and `config_default_enabled` is
/// `getGlobalConfig().claudeInChromeDefaultEnabled` (`None` is JS `undefined`,
/// which falls through to `false`).
pub fn should_enable_claude_in_chrome(
    chrome_flag: Option<bool>,
    non_interactive: bool,
    env: impl FnOnce(&str) -> Option<String>,
    config_default_enabled: Option<bool>,
) -> bool {
    // Disable by default in non-interactive sessions (SDK, CI).
    if non_interactive && chrome_flag != Some(true) {
        return false;
    }
    match chrome_flag {
        Some(true) => return true,
        Some(false) => return false,
        None => {}
    }
    if let Some(value) = env(CHROME_ENABLE_ENV) {
        if crate::config::is_env_truthy(&value) {
            return true;
        }
        if crate::attachments::is_env_defined_falsy(Some(&value)) {
            return false;
        }
    }
    config_default_enabled.unwrap_or(false)
}

/// `shouldAutoEnableClaudeInChrome` (`setup.ts:70-84`).
///
/// `cached_extension_installed` is
/// `isChromeExtensionInstalled_CACHED_MAY_BE_STALE()` ([`cached_chrome_extension_installed`]);
/// `feature_enabled` is the cached GrowthBook value for
/// `tengu_chrome_auto_enable` (default false). This build reads GrowthBook's
/// cached map and never talks to GrowthBook, so the caller supplies that leg.
pub fn should_auto_enable_claude_in_chrome(
    interactive: bool,
    cached_extension_installed: bool,
    is_ant: bool,
    feature_enabled: bool,
) -> bool {
    interactive && cached_extension_installed && (is_ant || feature_enabled)
}

/// `isChromeExtensionInstalled_CACHED_MAY_BE_STALE` (`setup.ts:348-383`).
///
/// The cached answer is returned immediately; the scan still runs, as legacy
/// kicks it in the background. Only a POSITIVE detection is persisted, and only
/// when the cache did not already hold `true`. A negative result is never
/// cached: a machine that shares the config file but has no local Chrome would
/// otherwise poison auto-enable forever (`setup.ts:351-360`).
pub fn cached_chrome_extension_installed(
    cached: Option<bool>,
    scan: impl FnOnce() -> bool,
    save_positive: impl FnOnce(),
) -> bool {
    let result = cached.unwrap_or(false);
    if scan() && cached != Some(true) {
        save_positive();
    }
    result
}

/// `createWrapperScript`'s path (`setup.ts:308-314`) for this Windows-only
/// build: `join(getClaudeConfigHomeDir(), 'chrome', 'chrome-native-host.bat')`.
///
/// The caller supplies the configuration home. Legacy's
/// `getClaudeConfigHomeDir()` is `$CLAUDE_CONFIG_DIR ?? ~/.doge`; this CLI's
/// writable home is `$CODENESS_CONFIG_DIR ?? ~/.codeness` and it treats `~/.doge`
/// as read-only reference state (`commands.rs::legacy_config_dir`), so the live caller passes
/// the Rust home. The manifest points at whatever path is generated, so
/// Chrome's lookup is unaffected by the choice.
pub fn chrome_wrapper_path(config_home: &Path) -> PathBuf {
    config_home.join("chrome").join("chrome-native-host.bat")
}

/// `createWrapperScript`'s bytes (`setup.ts:316-327`), including the trailing
/// newline and the exact REM lines. Measured against the template with
/// `bun`: 160 UTF-16 units for a `C:\Program Files\CodeNess\codeness.exe`
/// command, JSON-escaped as
/// `"@echo off\nREM Chrome native host wrapper script\nREM Generated by Claude Code - do not edit manually\n\"C:\\Program Files\\CodeNess\\codeness.exe\" --chrome-native-host\n"`.
pub fn chrome_wrapper_script(exec_command: &str) -> String {
    format!(
        "@echo off\nREM Chrome native host wrapper script\nREM Generated by Claude Code - do not edit manually\n{exec_command}\n"
    )
}

/// The `readFile` / `mkdir` / `writeFile` seam for the wrapper
/// (`setup.ts:329-345`).
///
/// Legacy's non-Windows branch also runs `chmod 0o755`; [`ChromePlatform`] has
/// no non-Windows variant in this build, so that arm is unreachable and has no
/// method here.
pub trait NativeHostWrapperFs {
    /// `readFile(path, 'utf-8').catch(() => null)`.
    fn read_to_string(&mut self, path: &Path) -> Option<String>;
    fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()>;
    fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()>;
}

/// `createWrapperScript` (`setup.ts:301-346`): content-compare, then
/// `mkdir -p`, then write. A matching wrapper is returned without touching the
/// directory or logging the creation line, exactly like legacy's early return.
pub fn create_chrome_wrapper_script_with(
    exec_command: &str,
    config_home: &Path,
    fs: &mut dyn NativeHostWrapperFs,
    log: &mut dyn FnMut(&str),
) -> std::io::Result<PathBuf> {
    let chrome_dir = config_home.join("chrome");
    let wrapper_path = chrome_wrapper_path(config_home);
    let script_content = chrome_wrapper_script(exec_command);
    if fs.read_to_string(&wrapper_path).as_deref() == Some(script_content.as_str()) {
        return Ok(wrapper_path);
    }
    fs.create_dir_all(&chrome_dir)?;
    fs.write(&wrapper_path, &script_content)?;
    log(&format!(
        "[Claude in Chrome] Created Chrome native host wrapper script: {}",
        wrapper_path.display()
    ));
    Ok(wrapper_path)
}

/// Production [`NativeHostWrapperFs`] over `std::fs`.
pub struct LiveNativeHostWrapperFs;

impl NativeHostWrapperFs for LiveNativeHostWrapperFs {
    fn read_to_string(&mut self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()> {
        std::fs::write(path, content)
    }
}

/// `getSessionBypassPermissionsMode()`'s env knob (`setup.ts:101-105`,
/// `CLAUDE_CHROME_PERMISSION_MODE`).
pub const CHROME_PERMISSION_MODE_ENV: &str = "CLAUDE_CHROME_PERMISSION_MODE";

/// `setupClaudeInChrome`'s native-build `mcpConfig` entry (`setup.ts:124-136`).
///
/// Legacy keys the map by the server name; the Rust value keeps the name on the
/// entry so a caller can merge it into a dynamic map. `env` is present only when
/// `getSessionBypassPermissionsMode()` is true, exactly like the
/// `...(hasEnv && { env })` spread. Key order in [`Self::to_json`] is the
/// object-literal order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeMcpServerConfig {
    pub name: &'static str,
    pub server_type: &'static str,
    pub command: String,
    pub args: Vec<String>,
    pub scope: &'static str,
    pub env: Vec<(String, String)>,
}

impl ChromeMcpServerConfig {
    /// The `mcpConfig[CLAUDE_IN_CHROME_MCP_SERVER_NAME]` object as
    /// `JSON.stringify` would render it (no pretty printing).
    pub fn to_json(&self) -> JsValue {
        let mut entries = vec![
            (js_key("type"), JsValue::string(self.server_type)),
            (js_key("command"), JsValue::string(&self.command)),
            (
                js_key("args"),
                JsValue::Array(self.args.iter().map(|arg| JsValue::string(arg)).collect()),
            ),
            (js_key("scope"), JsValue::string(self.scope)),
        ];
        if !self.env.is_empty() {
            entries.push((
                js_key("env"),
                JsValue::Object(
                    self.env
                        .iter()
                        .map(|(key, value)| (js_key(key), JsValue::string(value)))
                        .collect(),
                ),
            ));
        }
        JsValue::Object(entries)
    }
}

/// The native-build `mcpConfig` value (`setup.ts:107-136`).
pub fn chrome_mcp_server_config(
    exec_path: &Path,
    bypass_permissions: bool,
) -> ChromeMcpServerConfig {
    let mut env = Vec::new();
    if bypass_permissions {
        env.push((
            CHROME_PERMISSION_MODE_ENV.to_owned(),
            "skip_all_permission_checks".to_owned(),
        ));
    }
    ChromeMcpServerConfig {
        name: CLAUDE_IN_CHROME_MCP_SERVER_NAME,
        server_type: "stdio",
        command: exec_path.display().to_string(),
        args: vec!["--claude-in-chrome-mcp".to_owned()],
        scope: "dynamic",
        env,
    }
}

/// Why the setup ran. Legacy has two call sites with different wiring:
/// the explicit `--chrome` branch appends allowed tools and the system prompt
/// (`main.tsx:1542-1563`), while auto-enable attaches only the MCP config plus
/// the skill hint (`:1567-1581`). The composition below returns all three in
/// both cases; the mode is carried so the caller (and its report) can tell them
/// apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeEnableMode {
    Explicit,
    Auto,
}

/// The inputs `setupClaudeInChrome` reads at call time.
#[derive(Debug, Clone, Copy)]
pub struct ChromeSetupOptions<'a> {
    /// `process.execPath`.
    pub exec_path: &'a Path,
    /// The writable configuration home that holds `chrome/`.
    pub config_home: &'a Path,
    /// `getSessionBypassPermissionsMode()`.
    pub bypass_permissions: bool,
}

/// What the setup composition produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeSetupOutcome {
    pub mcp_server: ChromeMcpServerConfig,
    pub allowed_tools: Vec<String>,
    pub system_prompt: &'static str,
    /// Present when the wrapper was created or already matched.
    pub wrapper_path: Option<PathBuf>,
    /// Present when the wrapper could not be created; the installer was not
    /// called in that case.
    pub wrapper_error: Option<String>,
    /// Present when the installer ran. The r135 installer is infallible at this
    /// seam: it logs per-browser failures and returns what it did.
    pub install: Option<NativeHostInstallOutcome>,
}

/// `setupClaudeInChrome` (`setup.ts:91-171`) with every side effect injected.
///
/// Legacy order, including the fire-and-forget shape:
/// 1. Build the MCP entry, allowed tools and system prompt first; they are
///    returned even when every install step fails.
/// 2. Create the wrapper. A failure is logged with the chain's catch message
///    (`[Claude in Chrome] Failed to install native host: …`) and skips the
///    installer, exactly like the rejected promise in `setup.ts:113-122`.
/// 3. Call the installer exactly once with the wrapper path.
///
/// Legacy does not await the step-2/3 chain; this port is synchronous because
/// `/chrome` must report what happened. The side-effect sequence is unchanged.
pub fn setup_claude_in_chrome_with(
    options: ChromeSetupOptions<'_>,
    wrapper_fs: &mut dyn NativeHostWrapperFs,
    installer: &mut dyn FnMut(&str) -> NativeHostInstallOutcome,
    log: &mut dyn FnMut(&str),
) -> ChromeSetupOutcome {
    let mcp_server = chrome_mcp_server_config(options.exec_path, options.bypass_permissions);
    // `.bat` content: the `path` field of Chrome's manifest cannot carry
    // arguments, so the wrapper exists to hold `--chrome-native-host`.
    let exec_command = format!("\"{}\" --chrome-native-host", options.exec_path.display());
    let (wrapper_path, wrapper_error, install) = match create_chrome_wrapper_script_with(
        &exec_command,
        options.config_home,
        wrapper_fs,
        log,
    ) {
        Ok(path) => {
            let install = installer(&path.to_string_lossy());
            (Some(path), None, Some(install))
        }
        Err(error) => {
            log(&format!(
                "[Claude in Chrome] Failed to install native host: {error}"
            ));
            (None, Some(error.to_string()), None)
        }
    };
    ChromeSetupOutcome {
        mcp_server,
        allowed_tools: chrome_allowed_tools(),
        system_prompt: chrome_system_prompt(),
        wrapper_path,
        wrapper_error,
        install,
    }
}

/// `setupClaudeInChrome` against the live machine: the real configuration
/// home, `std::fs`, the r135 manifest installer, and `crate::log_debug`.
///
/// This is the function that gives `install_chrome_native_host_manifest` two
/// live callers: `/chrome` and the startup hook in `main.rs`, each of which
/// reaches it only when its enable gate is on.
pub fn setup_claude_in_chrome_live(
    exec_path: &Path,
    config_home: &Path,
    bypass_permissions: bool,
) -> ChromeSetupOutcome {
    setup_claude_in_chrome_with(
        ChromeSetupOptions {
            exec_path,
            config_home,
            bypass_permissions,
        },
        &mut LiveNativeHostWrapperFs,
        &mut |manifest_path| install_chrome_native_host_manifest(manifest_path),
        &mut |message| crate::log_debug(message),
    )
}

/// `CLAUDE_IN_CHROME_SKILL_HINT` (`prompt.ts:76`), the text the auto-enable
/// branch appends (`main.tsx:1577-1578`).
///
/// Legacy picks the `_WITH_WEBBROWSER` variant only when the `WEB_BROWSER_TOOL`
/// feature and Bun's `WebView` are both present. This binary is neither, so the
/// plain hint is the reachable one.
pub const CLAUDE_IN_CHROME_SKILL_HINT: &str = "**Browser Automation**: Chrome browser tools are available via the \"claude-in-chrome\" skill. CRITICAL: Before using any mcp__claude-in-chrome__* tools, invoke the skill by calling the Skill tool with skill: \"claude-in-chrome\". The skill provides browser automation instructions and enables the tools.";

/// Every fact the startup hook reads (`src/main.tsx:1531-1538`), injected.
///
/// `chrome_flag` is `getChromeFlagOverride()`: `Some(true)` for `--chrome`,
/// `Some(false)` for `--no-chrome`, `None` when neither was passed.
/// `subscriber` is `isClaudeAISubscriber()`; the legacy `"external" === 'ant'`
/// disjunct is a build constant and is false in this build. `is_ant` is
/// `USER_TYPE === 'ant'`, the auto-enable leg. The three config values are
/// `getGlobalConfig()` keys; `feature_enabled` is
/// `cachedGrowthBookFeatures.tengu_chrome_auto_enable` with legacy's `false`
/// default.
pub struct ChromeStartupInputs<'a> {
    pub chrome_flag: Option<bool>,
    pub non_interactive: bool,
    pub subscriber: bool,
    pub is_ant: bool,
    pub config_default_enabled: Option<bool>,
    pub cached_extension_installed: Option<bool>,
    pub feature_enabled: bool,
    pub env: &'a mut dyn FnMut(&str) -> Option<String>,
    pub scan: &'a mut dyn FnMut() -> bool,
    pub save_positive: &'a mut dyn FnMut(),
}

/// The startup decision (`main.tsx:1537-1538`), in legacy's order:
/// the explicit gate (narrowed by the subscriber check), then auto-enable only
/// when explicit is false. `shouldAutoEnableClaudeInChrome` short-circuits, so
/// no extension scan runs for an explicit enable.
pub fn chrome_startup_mode(inputs: ChromeStartupInputs<'_>) -> Option<ChromeEnableMode> {
    let ChromeStartupInputs {
        chrome_flag,
        non_interactive,
        subscriber,
        is_ant,
        config_default_enabled,
        cached_extension_installed,
        feature_enabled,
        env,
        scan,
        save_positive,
    } = inputs;
    let explicit = should_enable_claude_in_chrome(
        chrome_flag,
        non_interactive,
        |name: &str| env(name),
        config_default_enabled,
    ) && subscriber;
    if explicit {
        return Some(ChromeEnableMode::Explicit);
    }
    let cached = cached_chrome_extension_installed(
        cached_extension_installed,
        || scan(),
        || save_positive(),
    );
    should_auto_enable_claude_in_chrome(!non_interactive, cached, is_ant, feature_enabled)
        .then_some(ChromeEnableMode::Auto)
}

/// What the startup hook injects into the session (`main.tsx:1545-1557`,
/// `:1570-1578`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeStartupWiring {
    pub mode: ChromeEnableMode,
    pub mcp_server: ChromeMcpServerConfig,
    /// The 17 browser-tool grants for an explicit enable; empty for
    /// auto-enable, which grants no tools.
    pub allowed_tools: Vec<String>,
    /// `BASE_CHROME_PROMPT` for an explicit enable, the short skill hint for
    /// auto-enable.
    pub prompt_append: &'static str,
}

/// Run the enable decision and, when a gate holds, the setup composition.
///
/// Legacy's asymmetry is preserved exactly:
/// * explicit enable calls `setupClaudeInChrome` and merges its MCP entry,
///   allowed tools and system prompt; a thrown setup is fatal
///   (`main.tsx:1558-1567` prints `Error: Failed to run with Claude in Chrome.`
///   and exits 1);
/// * auto-enable merges only the MCP entry and appends the skill hint; a thrown
///   setup is logged and swallowed (`:1579-1582`), so the session still runs.
///
/// The live setup composition does not currently have a throwing arm, so the
/// failure tests below drive `setup` with an injected `Err`; this is the shape
/// legacy's `try/catch` has, kept so a future live failure cannot silently
/// become a fatal session.
pub fn chrome_startup_wiring(
    inputs: ChromeStartupInputs<'_>,
    setup: &mut dyn FnMut() -> Result<ChromeSetupOutcome, String>,
    log: &mut dyn FnMut(&str),
) -> Result<Option<ChromeStartupWiring>, String> {
    let Some(mode) = chrome_startup_mode(inputs) else {
        return Ok(None);
    };
    match setup() {
        Ok(outcome) => {
            let (allowed_tools, prompt_append) = match mode {
                ChromeEnableMode::Explicit => {
                    (outcome.allowed_tools.clone(), outcome.system_prompt)
                }
                ChromeEnableMode::Auto => (Vec::new(), CLAUDE_IN_CHROME_SKILL_HINT),
            };
            Ok(Some(ChromeStartupWiring {
                mode,
                mcp_server: outcome.mcp_server,
                allowed_tools,
                prompt_append,
            }))
        }
        Err(error) if mode == ChromeEnableMode::Explicit => {
            log(&format!("[Claude in Chrome] Error: {error}"));
            Err(error)
        }
        Err(error) => {
            log(&format!("[Claude in Chrome] Error (auto-enable): {error}"));
            Ok(None)
        }
    }
}

/// Prefix the Chrome prompt to the user's append text, legacy's
/// `${chromeSystemPrompt}\n\n${appendSystemPrompt}` (`main.tsx:1555-1557`,
/// `:1577-1578`). A `None` or empty user append leaves the Chrome text alone.
pub fn merge_chrome_prompt(chrome: &str, existing: Option<&str>) -> String {
    match existing.filter(|text| !text.is_empty()) {
        Some(existing) => format!("{chrome}\n\n{existing}"),
        None => chrome.to_owned(),
    }
}

/// The text report `/chrome` appends after it runs the setup. The legacy
/// command has no equivalent block, but a text front end cannot silently
/// attach a dynamic MCP server the way `main.tsx` does, so the report names the
/// entry that was advertised and what happened to the native host.
pub fn chrome_setup_report(outcome: &ChromeSetupOutcome, mode: ChromeEnableMode) -> String {
    let mode_label = match mode {
        ChromeEnableMode::Explicit => "explicit",
        ChromeEnableMode::Auto => "auto-enabled",
    };
    let mut lines = Vec::new();
    match (&outcome.wrapper_path, &outcome.wrapper_error) {
        (Some(path), None) => {
            lines.push(format!(
                "Claude in Chrome setup ({mode_label}): wrapper {}",
                path.display()
            ));
            if let Some(install) = &outcome.install {
                lines.push(format!(
                    "Native host manifest: {} (changed this run: {})",
                    install.manifest_path.display(),
                    if install.manifest_updated { "yes" } else { "no" }
                ));
            }
        }
        (None, Some(error)) => lines.push(format!(
            "Claude in Chrome setup ({mode_label}) failed: {error}. The native host was not installed."
        )),
        _ => {}
    }
    lines.push(format!(
        "MCP server advertised: {}",
        js_stringify(&outcome.mcp_server.to_json())
    ));
    lines.push(format!(
        "Allowed tools: {} (mcp__claude-in-chrome__*)",
        outcome.allowed_tools.len()
    ));
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Native host framing and message dispatch (`chromeNativeHost.ts`)
// ---------------------------------------------------------------------------
//
// Ported from `src/utils/claudeInChrome/chromeNativeHost.ts`. Every byte
// asserted for this section was printed by driving that file's real classes in
// `.tmp-vim-probe/chromeq2/` (see `ORACLE.md` there); the wire bodies are
// reproduced with `JsValue`, never `serde_json`, for the reasons measured at
// the bottom of this comment.
//
// Nothing here touches a socket, a process, or a browser. The host's two
// transports are injected as `&mut impl Write` (Chrome's stdout) and a client
// id list, so the exact bytes that WOULD go on the wire are assertable without
// a Chrome, a pipe, or a child process.
//
// ## The two flags, and which one this is
//
// `bootstrap.rs:231` routes BOTH `--chrome-native-host` and
// `--claude-in-chrome-mcp` to `DispatchTarget::Chrome`, and both are stubbed by
// `main.rs`. They are different programs:
//
// * `--chrome-native-host` -> `runChromeNativeHost()` (chromeNativeHost.ts:59).
//   Speaks Chrome's length-prefixed native-messaging protocol on stdio and
//   bridges it to a local socket server that MCP clients connect to. THIS is
//   the one ported below.
// * `--claude-in-chrome-mcp` -> `runClaudeInChromeMcpServer()`
//   (mcpServer.ts:248). That is a `@modelcontextprotocol/sdk`
//   `StdioServerTransport` server wrapping `createClaudeForChromeMcpServer`
//   from the unpublished `@ant/claude-for-chrome-mcp` package, plus analytics
//   sink startup and `process.exit(0)` on stdin end. Its wire protocol is
//   JSON-RPC framing (`Content-Length:` headers), NOT native messaging, and its
//   tool behaviour lives entirely inside a vendor package this repo only has a
//   shim of (`node_modules/@ant/claude-for-chrome-mcp/index.ts`). Not ported.

/// `VERSION` (chromeNativeHost.ts:26), reported by `get_status`.
pub const CHROME_NATIVE_HOST_VERSION: &str = "1.0.0";

/// `MAX_MESSAGE_SIZE` (chromeNativeHost.ts:27). Chrome's own limit is 1 MiB;
/// the host applies it to BOTH directions, and rejects a declared length of
/// zero as well (it is `length === 0 || length > MAX`, not `>=`).
pub const CHROME_MAX_MESSAGE_SIZE: usize = 1024 * 1024;

/// Per-client outbound frames queued before the bridge starts dropping them.
/// A stalled MCP client must not let the host buffer unbounded Chrome traffic.
const CHROME_MCP_CLIENT_QUEUE: usize = 32;

/// `sendChromeMessage` (chromeNativeHost.ts:50-57): a little-endian u32 byte
/// count of the UTF-8 body, then the body. Two writes, no delimiter, no flush.
///
/// It has NO guards. `Buffer.from(message, 'utf-8')` and `writeUInt32LE` accept
/// any string and any length that fits a u32, so a >1 MiB body is written
/// happily — the 1 MiB ceiling is only checked on the READ side
/// (`chromeNativeHost.ts:381,480`). Measured: an empty string emits a bare
/// `00 00 00 00` zero-length frame, and a 4 MiB body emits `00 00 40 00` with
/// all 4 MiB behind it. Do not "fix" this by adding a size check here.
pub fn send_chrome_message(output: &mut impl std::io::Write, message: &str) -> std::io::Result<()> {
    let bytes = message.as_bytes();
    let len = u32::try_from(bytes.len())
        .map_err(|_| std::io::Error::other("Chrome native message exceeds u32 length"))?;
    output.write_all(&len.to_le_bytes())?;
    output.write_all(bytes)?;
    Ok(())
}

/// Read one frame from a peer that uses the same native-messaging framing,
/// decoding the body the way Node does. Returns `Ok(None)` on a clean EOF and
/// `Err(ChromeFrameRead::InvalidLength)` for a length outside
/// `1..=CHROME_MAX_MESSAGE_SIZE`, which the legacy reader treats as a
/// disconnect rather than an error to report (see [`read_chrome_frame`]).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ChromeFrameRead {
    /// Clean EOF before any header byte: the peer closed the pipe.
    Eof,
    /// `length === 0 || length > MAX_MESSAGE_SIZE`. The offending length.
    InvalidLength(u32),
    /// Header or body cut short mid-frame.
    Truncated,
    /// The body was not valid JSON per `JSON.parse`.
    Malformed,
}

/// One frame's worth of bytes read from a transport: the body, nothing else.
/// Kept separate from decoding so a caller can feed a partial read.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_chrome_frame_bytes(input: &mut impl std::io::Read) -> Result<Vec<u8>, ChromeFrameRead> {
    let mut header = [0u8; 4];
    // Legacy reads the whole stream through one accumulator and only consumes 4
    // bytes at a time, so a header split across reads is simply "not yet".
    if let Err(e) = read_exact_or_eof(input, &mut header) {
        return Err(e);
    }
    let length = u32::from_le_bytes(header);
    if length == 0 || length as usize > CHROME_MAX_MESSAGE_SIZE {
        return Err(ChromeFrameRead::InvalidLength(length));
    }
    let mut body = vec![0u8; length as usize];
    match read_exact_or_eof(input, &mut body) {
        Ok(()) => Ok(body),
        Err(ChromeFrameRead::Eof) => Err(ChromeFrameRead::Truncated),
        Err(other) => Err(other),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_exact_or_eof(
    input: &mut impl std::io::Read,
    buf: &mut [u8],
) -> Result<(), ChromeFrameRead> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(if filled == 0 {
                    ChromeFrameRead::Eof
                } else {
                    ChromeFrameRead::Truncated
                });
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(ChromeFrameRead::Truncated),
        }
    }
    Ok(())
}

/// What [`ChromeMessageReader::read`] can report. The first three arms are
/// exactly the three things the legacy `read()` promise can do; the fourth
/// splits one of them so a caller can log the offending length.
#[derive(Debug, PartialEq, Eq)]
pub enum ChromeRead {
    /// One complete frame body, undecoded. Legacy hands the caller a
    /// `string`, but `runChromeNativeHost` passes it straight to
    /// `handleMessage`, which re-parses it; keeping bytes here means the
    /// `toString('utf-8')` lossy-decode happens once, in the dispatcher.
    Frame(Vec<u8>),
    /// `null` — break the dispatch loop, via the `end` or `error` stdin
    /// handler (`:451-465`).
    Disconnect,
    /// A declared length of `0` or `> CHROME_MAX_MESSAGE_SIZE`. Legacy resolves
    /// the parked read with `null` too, so the process outcome is identical to
    /// [`Disconnect`] — but it first logs `Invalid message length: ${length}`
    /// and sends NO frame to Chrome, unlike every malformed-body path. Kept
    /// distinct so that difference reaches a sink instead of being flattened
    /// away. Also note it consumed nothing: see the buffer rule below.
    InvalidLength(u32),
    /// The promise is still pending: fewer than 4 buffered bytes, or a body
    /// that has not fully arrived. The caller must feed more input.
    NeedData,
}

/// `ChromeMessageReader` (chromeNativeHost.ts:440-527) — the stdin framing
/// state machine.
///
/// The whole class is two fields and a method (`buffer`, `closed`,
/// `tryProcessMessage`); the `pendingResolve` promise is Node's way of parking
/// a caller until data arrives, and in a synchronous port that is simply the
/// [`ChromeRead::NeedData`] arm. That is why this type holds no thread, no waker
/// and no lock: it is a pure buffer pump, which also makes it the only part of
/// `chromeNativeHost.ts` testable without a fake stdin emitter.
///
/// ## The rules, and where each one bites
///
/// * A frame is delivered per `read`, never per chunk. Legacy's
///   `tryProcessMessage` has no loop (`:468-499`), so two frames arriving in
///   one chunk come out of two successive reads — pinned by
///   `reader_delivers_two_frames_from_one_chunk_one_per_read`.
/// * A length outside `1..=CHROME_MAX_MESSAGE_SIZE` resolves `null` WITHOUT
///   consuming anything (`:480-485` returns before the subarray). The buffer
///   therefore still holds the bad header and every later `read` reports it
///   again; the oracle logs it twice for one chunk precisely because its
///   harness reads twice.
/// * The two guards in the source differ and are merged here: `read`'s
///   pre-check (`:507-517`) requires `length > 0 && length <= MAX` and only
///   then consumes, and its failure path parks and re-checks via
///   `tryProcessMessage`, which logs. Both agree on what is deliverable, so
///   one condition serves.
/// * `closed` is sticky and checked first (`:502`): after `end`, every `read`
///   returns `Disconnect` without looking at the buffer, so **a complete frame
///   still buffered at EOF is dropped**. Measured against real bun in
///   `.tmp-vim-probe/chromeq2/reader_oracle.mjs` case I: push a whole frame,
///   then `end`, then read → `null`, not the frame.
#[derive(Debug, Default)]
pub struct ChromeMessageReader {
    /// `private buffer = Buffer.alloc(0)`
    buffer: Vec<u8>,
    /// `private closed = false`, set by BOTH the `end` and the `error` handler
    /// (`:451-465`), which is why this port has one `close` for both.
    closed: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ChromeMessageReader {
    pub fn new() -> Self {
        Self::default()
    }

    /// `process.stdin.on('data')` (`:446-449`) — append only.
    ///
    /// Legacy's handler also calls `tryProcessMessage`, but that begins with
    /// `if (!this.pendingResolve) return` (`:469-471`), and in a synchronous
    /// pump there is never a parked reader when a chunk arrives: the pump
    /// appends and THEN calls `read`. So the whole observable effect of a
    /// `data` event here is the append, and every frame leaves through
    /// [`read`](Self::read). This matters for ordering: pushing two complete
    /// frames and then reading twice must deliver frame 1 then frame 2, which
    /// an eager consume-on-push would break (the first frame would be returned
    /// to the pusher and the buffer would diverge from legacy's).
    pub fn push_chunk(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    /// Bytes currently in `buffer` — the exact state legacy's `this.buffer`
    /// holds. Exposed because the class has no accessor and the value is the
    /// assertion: it proves a rejected length consumed nothing.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn buffered(&self) -> &[u8] {
        &self.buffer
    }

    /// The `end` and `error` handlers (`:451-465`). Both do the same two things:
    /// set `closed`, and resolve a parked read with `null`.
    pub fn close(&mut self) {
        self.closed = true;
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// `async read()` (`:501-526`).
    pub fn read(&mut self) -> ChromeRead {
        if self.closed {
            return ChromeRead::Disconnect;
        }
        self.try_process_message()
    }

    /// `tryProcessMessage` (`:468-499`).
    fn try_process_message(&mut self) -> ChromeRead {
        if self.buffer.len() < 4 {
            return ChromeRead::NeedData;
        }
        let length = u32::from_le_bytes([
            self.buffer[0],
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
        ]);
        if length == 0 || length as usize > CHROME_MAX_MESSAGE_SIZE {
            // `log(\`Invalid message length: ${length}\`)` then resolve(null).
            // NOTE: no `closed = true` and no buffer drain.
            return ChromeRead::InvalidLength(length);
        }
        if self.buffer.len() < 4 + length as usize {
            return ChromeRead::NeedData;
        }
        let body = self.buffer[4..4 + length as usize].to_vec();
        self.buffer.drain(..4 + length as usize);
        ChromeRead::Frame(body)
    }
}

/// `runChromeNativeHost`'s `while (true)` loop (chromeNativeHost.ts:70-78).
#[derive(Debug, PartialEq, Eq)]
pub enum ChromePumpEnd {
    /// stdin `end` (or `error`): the loop broke on a `null` read, and legacy
    /// would now call `host.stop()`.
    Eof,
    /// A declared length outside `1..=CHROME_MAX_MESSAGE_SIZE` broke the loop.
    /// The offending length, which is also the only thing logged about it.
    ///
    /// Separate from [`Eof`](Self::Eof) because the observable difference is
    /// the whole point: legacy resolves `null` for BOTH, but this one sends
    /// Chrome no frame at all, while EOF after a valid frame leaves that
    /// frame's reply on the wire. Flattening them would let a wiring round
    /// "handle" a bad length by replying to it.
    InvalidLength(u32),
}

/// Drive stdin frames into [`handle_chrome_message`] until the stream ends.
///
/// `next_chunk` is stdin. It is called ONLY when the reader reports
/// [`ChromeRead::NeedData`], so the interleaving of reads and framing stays the
/// reader's, not the caller's. Returning `None` is the `end` event — it sets
/// `closed` and lets the next `read` produce the `null` that breaks legacy's
/// loop, which is also what makes a half-arrived frame at EOF unrecoverable
/// (`:502` checks `closed` before the buffer).
///
/// `now` is `Date.now()`, called once per message exactly as legacy does,
/// because a `ping` reply stamps its timestamp at that moment and nothing else
/// reads a clock. Both closures rather than values so a test can hand over a
/// script and production can hand over the real stream and clock.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn pump_chrome_stdin<S, F, N>(
    reader: &mut ChromeMessageReader,
    clients: &mut ChromeMcpClients,
    sink: &mut S,
    now: &mut N,
    next_chunk: &mut F,
) -> ChromePumpEnd
where
    S: ChromeHostSink + ?Sized,
    F: FnMut() -> Option<Vec<u8>>,
    N: FnMut() -> f64,
{
    loop {
        // CONTRACT for `next_chunk`: an empty `Some(vec![])` does not advance
        // the reader, so returning one forever would spin this loop. Legacy
        // cannot spin — a `data` event that leaves the buffer under 4 bytes
        // simply keeps the promise pending and the process idles in the event
        // loop. A real stdin gives `None` at EOF rather than empty chunks, so
        // this is a caller bug and not a state the protocol can produce; it is
        // recorded because it is the one place the port is less forgiving than
        // the original.
        let outcome = loop {
            match reader.read() {
                ChromeRead::NeedData => match next_chunk() {
                    Some(chunk) => reader.push_chunk(&chunk),
                    None => reader.close(),
                },
                arrived => break arrived,
            }
        };
        match outcome {
            ChromeRead::Frame(body) => {
                handle_chrome_message(clients, &body, now(), sink);
            }
            ChromeRead::InvalidLength(length) => {
                // The ONLY side effect before the break is the log: no frame
                // goes to Chrome (`:481-483`). That is what makes this diverge
                // from every other malformed-input path, each of which answers
                // `{"type":"error","error":"Invalid message format"}`.
                sink.log(&format!("Invalid message length: {length}"));
                return ChromePumpEnd::InvalidLength(length);
            }
            ChromeRead::Disconnect => return ChromePumpEnd::Eof,
            // The inner loop only breaks on a non-`NeedData` outcome; the arm is
            // here because the match must be exhaustive.
            ChromeRead::NeedData => unreachable!("inner loop drained NeedData"),
        }
    }
}

/// `JSON.stringify({type:"error", error})` — the shape every rejection and the
/// unknown-type default share. Key order is the literal's order in the source
/// (`chromeNativeHost.ts:252-256`), which is why this builds a `JsValue`
/// rather than formatting a string.
fn chrome_error_frame(error: &str) -> JsValue {
    JsValue::Object(vec![
        (units("type"), JsValue::string("error")),
        (units("error"), JsValue::string(error)),
    ])
}

/// `const { type: _, ...data } = message` on a `.passthrough()`-parsed object:
/// the same members in the same order with `type` removed. Verified against
/// zod 4.3.6 — `.passthrough()` hoists the known `type` key to the front, but
/// because `type` is never an array index that hoist cannot reorder anything
/// else, so dropping it from a JS-ordered object reproduces `data` exactly.
fn without_type(entries: &[(Vec<u16>, JsValue)]) -> JsValue {
    JsValue::Object(
        entries
            .iter()
            .filter(|(k, _)| k.as_slice() != units("type").as_slice())
            .cloned()
            .collect(),
    )
}

/// What the host writes, per transport. Injected so a test can assert exact
/// bytes and the eventual CLI wiring can point these at real stdout and real
/// sockets. `log` mirrors `console.error` (stderr): it is carried for
/// observability only and is not part of the wire protocol.
pub trait ChromeHostSink {
    /// One native-messaging frame to Chrome on stdout.
    fn to_chrome(&mut self, json: &str);
    /// One already-framed buffer to one MCP client socket. The host builds it
    /// ONCE and hands the same bytes to every client (`:306-312`), so this
    /// takes the frame, not the value.
    fn to_mcp_client(&mut self, client: u32, frame: &[u8]);
    /// `console.error("[Claude Chrome Native Host] <line>")`.
    fn log(&mut self, line: &str);
}

/// The `mcpClients` Map plus `nextClientId`, and the frame pump that
/// `handleMcpClient` runs on socket data. Insertion-ordered like a `Map`.
#[derive(Debug)]
pub struct ChromeMcpClients {
    next_id: u32,
    clients: Vec<(u32, Vec<u8>)>,
}

/// `private nextClientId = 1` (`:105`). NOT `Default::default()`: a derived
/// zero-based counter makes the first MCP client id 0, and legacy's first client
/// is 1. The id is not cosmetic — it is the argument of the
/// `Failed to send to MCP client {id}` log (`:310`, `:335`), so a zero-based
/// port mislabels every failure line, and it is also what a wiring round keys
/// its socket table on.
impl Default for ChromeMcpClients {
    fn default() -> Self {
        Self {
            next_id: 1,
            clients: Vec::new(),
        }
    }
}

impl ChromeMcpClients {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn count(&self) -> usize {
        self.clients.len()
    }

    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.clients.iter().map(|(id, _)| *id)
    }

    /// `handleMcpClient` up to and including the `mcp_connected` notification.
    /// The first client is id 1 (`nextClientId = 1`, post-increment).
    pub fn connect<S: ChromeHostSink + ?Sized>(&mut self, sink: &mut S) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.clients.push((id, Vec::new()));
        sink.log(&format!(
            "MCP client {id} connected. Total clients: {}",
            self.clients.len()
        ));
        sink.to_chrome(&js_stringify(&JsValue::Object(vec![(
            units("type"),
            JsValue::string("mcp_connected"),
        )])));
        id
    }

    /// The socket `close` handler: log first (with size still counting this
    /// client, hence `size - 1`), then remove, then notify Chrome.
    pub fn disconnect<S: ChromeHostSink + ?Sized>(&mut self, id: u32, sink: &mut S) {
        sink.log(&format!(
            "MCP client {id} disconnected. Remaining clients: {}",
            self.clients.len().saturating_sub(1)
        ));
        self.clients.retain(|(other, _)| *other != id);
        sink.to_chrome(&js_stringify(&JsValue::Object(vec![(
            units("type"),
            JsValue::string("mcp_disconnected"),
        )])));
    }

    /// The socket `data` handler. Appends to this client's buffer and pumps
    /// every complete frame; returns `Some(length)` for the length that made
    /// legacy call `socket.destroy()`, in which case the remaining buffer is
    /// left in place exactly as the abandoned handler does.
    ///
    /// A frame body that fails to parse is dropped WITHOUT a reply
    /// (`:410-412` logs and swallows), and the loop continues to the next
    /// frame. Verified: body `null` and body `{bad` produce no frame at all,
    /// while body `5` and body `[1,2]` DO produce `{"type":"tool_request"}` —
    /// `jsonParse` succeeds on those and `request.method` is simply
    /// `undefined`, which `JSON.stringify` omits.
    pub fn handle_socket_data<S: ChromeHostSink + ?Sized>(
        &mut self,
        id: u32,
        chunk: &[u8],
        sink: &mut S,
    ) -> Option<u32> {
        let Some((_, buffer)) = self.clients.iter_mut().find(|(other, _)| *other == id) else {
            return None;
        };
        buffer.extend_from_slice(chunk);
        loop {
            if buffer.len() < 4 {
                return None;
            }
            let length = u32::from_le_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]);
            if length == 0 || length as usize > CHROME_MAX_MESSAGE_SIZE {
                sink.log(&format!(
                    "Invalid message length from MCP client {id}: {length}"
                ));
                // `socket.destroy()` then `return`: the bytes already in the
                // buffer are never parsed.
                return Some(length);
            }
            if buffer.len() < 4 + length as usize {
                return None;
            }
            let body = buffer[4..4 + length as usize].to_vec();
            buffer.drain(..4 + length as usize);
            // `toString('utf-8')`, i.e. lossy, before the parse.
            let text = String::from_utf8_lossy(&body);
            let request = match js_parse(&text) {
                Ok(value) => value,
                Err(_) => {
                    sink.log(&format!(
                        "Failed to parse tool request from MCP client {id}:"
                    ));
                    continue;
                }
            };
            // `request.method` is read OUTSIDE any guard, so a body that parses
            // to `null` raises `TypeError: Cannot read properties of null` and
            // lands in the SAME catch as a parse failure: log, no frame, next
            // iteration. Measured (oracle row 24: body `null` produces no
            // frame at all), and it is the one shape in JSON that throws —
            // `5` and `[1,2]` parse fine AND `.method` is merely `undefined`,
            // so rows 26/27 DO emit `{"type":"tool_request"}`. Treating
            // `Null` like the missing-key case would forward a frame legacy
            // never sends, which Chrome would then wait on forever.
            if matches!(request, JsValue::Null) {
                sink.log(&format!(
                    "Failed to parse tool request from MCP client {id}:"
                ));
                continue;
            }
            let method = request.get("method");
            sink.log(&format!(
                "Forwarding tool request from MCP client {id}: {}",
                js_template_string(method)
            ));
            // `{type:'tool_request', method, params}` with either of the last
            // two absent when `undefined` — an omitted member is exactly what
            // `JSON.stringify` does. This one goes to CHROME (`:403`), not back
            // to the socket that produced it.
            let mut entries = vec![(units("type"), JsValue::string("tool_request"))];
            if let Some(value) = method {
                entries.push((units("method"), value.clone()));
            }
            if let Some(value) = request.get("params") {
                entries.push((units("params"), value.clone()));
            }
            sink.to_chrome(&js_stringify(&JsValue::Object(entries)));
        }
    }
}

/// `String(x)` as a template literal would coerce it (`${request.method}`),
/// for the log line only. Missing, `null`, numbers and objects each print
/// differently from how they serialize; `[object Object]` is the object case.
fn js_template_string(value: Option<&JsValue>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(JsValue::Null) => "null".to_string(),
        Some(JsValue::Bool(b)) => b.to_string(),
        Some(JsValue::Number(x)) => js_number_to_string(*x),
        Some(JsValue::Str(units)) => String::from_utf16_lossy(units),
        Some(JsValue::Array(items)) => items
            .iter()
            .map(|item| js_template_string(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(JsValue::Object(_)) => "[object Object]".to_string(),
    }
}

/// Outcome of one inbound Chrome message, for the caller's bookkeeping.
#[derive(Debug, PartialEq, Eq)]
pub enum ChromeDispatch {
    /// `jsonParse` threw, or the `.passthrough()` schema rejected: the host
    /// sent `{"type":"error","error":"Invalid message format"}`.
    Rejected,
    /// Handled by one of the four known `case` arms.
    Handled,
    /// Fell to `default`: an error frame naming the type was sent.
    UnknownType,
    /// `tool_response` / `notification` with no MCP clients attached. Legacy
    /// emits NOTHING at all in this case — no error, no forward, not even a
    /// count log. Settled from `:296` / `:318`, whose only statement is
    /// `if (this.mcpClients.size > 0)`.
    DroppedNoClients,
}

/// `ChromeNativeHost.handleMessage` (chromeNativeHost.ts:245-352).
///
/// `body` is the raw frame body as it arrived on stdin: it is decoded with
/// `String::from_utf8_lossy` first, because that is `Buffer#toString('utf-8')`.
/// Measured, and the reason not to hard-error on invalid UTF-8: a lone `0xC3`
/// before an ASCII `b` collapses to ONE U+FFFD while an overlong `0xC0 0x80`
/// becomes TWO — the same maximal-subpart rule Rust uses, so
/// `from_utf8_lossy` agrees with V8 on both — and a bad byte inside the `type`
/// string still reaches the switch as `{"type":"<U+FFFD>get_status"}`, which
/// then falls through to `Unknown message type`.
///
/// `now_ms` is `Date.now()`, taken as a parameter: only `ping` uses it and the
/// legacy value is `Date.now()`, so a test pins it and production passes the
/// clock. It is an `f64` because that is what JS numbers are; a millisecond
/// timestamp past 2^53 would print in exponential form exactly as V8 does.
pub fn handle_chrome_message<S: ChromeHostSink + ?Sized>(
    clients: &ChromeMcpClients,
    body: &[u8],
    now_ms: f64,
    sink: &mut S,
) -> ChromeDispatch {
    let text = String::from_utf8_lossy(body);
    let parsed = match js_parse(&text) {
        Ok(value) => value,
        Err(_) => {
            // The legacy line is `log('Invalid JSON from Chrome:', e.message)`;
            // the trailing V8 parse message is stderr only and is not ported.
            sink.log("Invalid JSON from Chrome:");
            sink.to_chrome(&js_stringify(&chrome_error_frame("Invalid message format")));
            return ChromeDispatch::Rejected;
        }
    };
    // `messageSchema` = `z.object({type: z.string()}).passthrough()`. Only an
    // object with a string `type` survives; `null`, `[1]`, `"x"`, `7`, `true`,
    // `{}` and `{"type":5}` all reject (rows 4-10 of the oracle), and every
    // shape REJECTED above still gets the one error frame with no detail.
    let JsValue::Object(entries) = &parsed else {
        sink.log("Invalid message from Chrome:");
        sink.to_chrome(&js_stringify(&chrome_error_frame("Invalid message format")));
        return ChromeDispatch::Rejected;
    };
    let type_value = entries
        .iter()
        .find(|(k, _)| k.as_slice() == units("type").as_slice())
        .map(|(_, v)| v);
    let Some(JsValue::Str(type_units)) = type_value else {
        sink.log("Invalid message from Chrome:");
        sink.to_chrome(&js_stringify(&chrome_error_frame("Invalid message format")));
        return ChromeDispatch::Rejected;
    };
    let message_type = String::from_utf16_lossy(type_units);
    sink.log(&format!("Handling Chrome message type: {message_type}"));

    match message_type.as_str() {
        "ping" => {
            sink.log("Responding to ping");
            sink.to_chrome(&js_stringify(&JsValue::Object(vec![
                (units("type"), JsValue::string("pong")),
                (units("timestamp"), JsValue::Number(now_ms)),
            ])));
            ChromeDispatch::Handled
        }
        "get_status" => {
            sink.to_chrome(&js_stringify(&JsValue::Object(vec![
                (units("type"), JsValue::string("status_response")),
                (
                    units("native_host_version"),
                    JsValue::string(CHROME_NATIVE_HOST_VERSION),
                ),
            ])));
            ChromeDispatch::Handled
        }
        "tool_response" | "notification" => {
            let is_response = message_type == "tool_response";
            if clients.count() == 0 {
                // No log, no frame, nothing. The `if` has no else.
                return ChromeDispatch::DroppedNoClients;
            }
            sink.log(&format!(
                "Forwarding {} to {} MCP clients",
                if is_response {
                    "tool response"
                } else {
                    "notification"
                },
                clients.count()
            ));
            let JsValue::Object(entries) = &parsed else {
                unreachable!("matched as an object above")
            };
            let data = without_type(entries);
            let json = js_stringify(&data);
            let body_bytes = json.as_bytes();
            // Built once, written to every client — the identical buffer, so
            // every client sees byte-identical frames.
            let mut frame = Vec::with_capacity(4 + body_bytes.len());
            frame.extend_from_slice(&(body_bytes.len() as u32).to_le_bytes());
            frame.extend_from_slice(body_bytes);
            for id in clients.ids() {
                sink.to_mcp_client(id, &frame);
            }
            ChromeDispatch::Handled
        }
        other => {
            sink.log(&format!("Unknown message type: {other}"));
            sink.to_chrome(&js_stringify(&chrome_error_frame(&format!(
                "Unknown message type: {other}"
            ))));
            ChromeDispatch::UnknownType
        }
    }
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

// ---------------------------------------------------------------------------
// Native host listener: bind / accept / shutdown (`chromeNativeHost.ts:110-235`)
// ---------------------------------------------------------------------------
//
// The transport half of `chromeNativeHost.ts`. `runChromeNativeHost`
// (`:59-82`) runs, in this order: `host.start()`, a stdin loop feeding
// `host.handleMessage` (already ported as [`pump_chrome_stdin`] +
// [`handle_chrome_message`]), then `host.stop()`. Everything below is
// `start`/`stop` and the accept side of `handleMcpClient` (`:354-433`); the
// per-client framing state and the `mcpClients` Map were already ported as
// [`ChromeMcpClients`] and are REUSED here unchanged, so the bytes on the wire
// come from the same code the tests at `.tmp-vim-probe/chromeq2` pinned.
//
// ## Transport (`getSecureSocketPath`, common.ts:481-486)
//   * win32 — a NAMED PIPE, `\\.\pipe\claude-mcp-browser-bridge-<user>`. The
//     name carries NO pid (`getSocketName`, common.ts:529-532), so exactly one
//     host can own it per user; that is the exclusive-bind rule below.
//   * else  — a UNIX SOCKET, deleted with the non-Windows targets (round 120).
// The naming is injected (a [`ChromeHostConfig`] carrying platform,
// username, pid), so the path is the pure, tested `secure_socket_path`; the
// OS bind itself keys on the compile-time `cfg`, because a binary built for
// Windows only ever runs Windows.
//
// ## Why tokio, with no new dependency
// The bind needs an async accept loop. `std::os::windows::net` (a stable
// `NamedPipeServer`) does not exist on this toolchain — measured E0432
// `unresolved import` on 1.98.1 (`.scratch-chrome-host`) — so the only STABLE
// named-pipe *server* available is `tokio::net::windows::named_pipe`, gated
// `#[cfg(all(windows, feature = "net"))]` in tokio-1.53.2
// `src/net/mod.rs` (`cfg_net_windows`). The workspace already declares that
// `net` feature (`Cargo.toml:43`, with `rt-multi-thread`/`macros`/`sync`/`time`/
// `io-util`/`fs`). So this section adds NO dependency.
//
// ## Measured bind semantics (this host; `.scratch-chrome-host` + `.tmp-vim-probe/pipebind`)
//   * A second `net.Server.listen()` on a claimed pipe name gives libuv
//     `EADDRINUSE` (`node v24: listen EADDRINUSE ... syscall 'listen'`). The
//     FIRST bind is therefore EXCLUSIVE. tokio expresses that with
//     `ServerOptions::first_pipe_instance(true)`; tokio's DEFAULT `create()` does
//     NOT error — it silently makes a SECOND pipe instance (measured: default
//     second create = OK; `first_pipe_instance` second = `PermissionDenied`, raw
//     5). The exclusive option is the one that reproduces legacy's rule.
//   * DIVERGENCE, kept visible on purpose: tokio surfaces the refusal as
//     `PermissionDenied`/WSAEACCES(5), not libuv's `EADDRINUSE`. The behaviour
//     (bind exclusive, a second host fails, the first keeps serving) is faithful;
//     the errno SPELLING is not, and cannot be — `CreateNamedPipe` has no
//     EADDRINUSE. Per the orchestrator's decision we return the clean `io::Error`
//     unchanged rather than fabricate Bun's text or the Bun source-dump death.
//   * A client `open()` while the pending instance has NOT yet called
//     `connect()` succeeds and waits (measured); a client `open()` when ZERO
//     instances exist fails `NotFound`/ERROR_FILE_NOT_FOUND(2) (measured). Hence
//     the accept loop creates the next pending instance BEFORE handing the
//     connected one to its task (tokio's documented accept-loop rule).
//   * Dropping the server handle releases the name: an exclusive rebind after
//     every instance is dropped succeeds (measured). That is the Windows
//     analogue of the `unlink` in `stop()`.
//
// ## What is source-only, NOT probed on this win32 box
// Node cannot bind AF_UNIX on Windows (`listen EACCES`, measured), so the unix
// socket bind / `chmod` / stale-sweep ordering is ported straight from
// `chromeNativeHost.ts:117-190` and `:213-232`, compiled against the installed
// `x86_64-unknown-linux-gnu` target, and unit-tested through the injected FS
// seams below. Only the real unix `bind()` is not exercised on this machine.

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{Sender, channel};

/// The ambient inputs a listener needs, resolved by the caller so the naming
/// stays the pure [`secure_socket_path`] rather than reading `os.userInfo()`
/// here. `pid` is `process.pid` (`:485` uses it in the unix socket filename).
#[derive(Debug, Clone)]
pub struct ChromeHostConfig {
    pub platform: ChromePlatform,
    pub username: String,
    pub pid: u32,
}

impl ChromeHostConfig {
    /// `getSecureSocketPath()`: the Windows named pipe (the unix `<dir>/<pid>.sock`
    /// arm was deleted with the non-Windows targets, round 120).
    pub fn socket_path(&self) -> String {
        secure_socket_path(self.platform, &self.username, self.pid)
    }

    /// Resolve the config for THIS machine: [`ChromePlatform::current`],
    /// `std::process::id()`, and the username through legacy's `getUsername`
    /// FALLBACK chain (`common.ts:534-540`).
    ///
    /// Legacy first tries `os.userInfo().username` and only on throw reads
    /// `USER || USERNAME || 'default'`. This port uses the env chain directly:
    /// `userInfo()` on unix is a `getpwuid` FFI call and on Windows a
    /// `GetUserNameEx` call, neither of which the workspace links (no new
    /// dependency is this lane's to add), and the env fallback is exactly the
    /// value legacy produces whenever `userInfo()` is unavailable — which on a
    /// stripped container is the common case. The `USER`/`USERNAME`/`default`
    /// order matches legacy byte for byte. Callers that CAN resolve
    /// `userInfo()` (a future `libc`/`windows-sys` addition) should build the
    /// struct directly rather than go through here, to stay ahead of this
    /// documented fallback.
    pub fn current() -> Self {
        Self {
            platform: ChromePlatform::current(),
            username: resolve_username_from_env(|key| std::env::var(key)),
            pid: std::process::id(),
        }
    }
}

/// The `USER || USERNAME || 'default'` fallback of legacy `getUsername`
/// (`common.ts:536-539`), factored out so it is testable without mutating
/// process-global environment in a parallel test binary.
///
/// Empty counts as absent: legacy's `process.env.USER || ...` treats `""` as
/// falsy, so an exported-but-empty `USER` falls through to `USERNAME` rather
/// than naming the socket `...-bridge-`. `os.userInfo()` is not reachable here
/// (needs FFI this lane may not add), so this is documented as the fallback leg
/// only.
fn resolve_username_from_env(
    mut from_env: impl FnMut(&str) -> Result<String, std::env::VarError>,
) -> String {
    for key in ["USER", "USERNAME"] {
        if let Ok(value) = from_env(key) {
            if !value.is_empty() {
                return value;
            }
        }
    }
    "default".to_string()
}

/// The shared mutable state the accept loop and the stdin pump both touch — the
/// one `ChromeNativeHost` instance's `mcpClients` + `nextClientId`, plus the
/// per-client writer queues and Chrome's stdout. A single-threaded event loop in
/// Node; here a `std::sync::Mutex` held ONLY across synchronous calls (never
/// across an `.await`), which is why no tokio mutex is needed.
struct HostCore {
    clients: ChromeMcpClients,
    writers: std::collections::HashMap<u32, Sender<Vec<u8>>>,
    /// Each connection's reader task, so it can be ABORTED.
    ///
    /// This exists because a named pipe has no graceful shutdown:
    /// `NamedPipeServer::poll_shutdown` is `poll_flush` (tokio-1.53.2
    /// `net/windows/named_pipe.rs:922`), so the ONLY way to close a connection is
    /// to drop the handle. `tokio::io::split` refcounts it, so both halves must
    /// go — and a reader parked on `read()` would sit there forever holding one.
    /// Aborting the reader drops its half; clearing the writer sender drops the
    /// other. That pair IS legacy's `socket.destroy()` (`:199`, `:383`).
    readers: std::collections::HashMap<u32, tokio::task::AbortHandle>,
    /// Queue to the dedicated stdout writer thread. The lock is never held
    /// across a (potentially blocking) stdout write: `to_chrome` enqueues
    /// with `try_send` and drops the frame when the queue is full, exactly
    /// like `to_mcp_client`. A Chrome that stops reading stalls only the
    /// writer thread — `stop()` can always take the lock and abort readers.
    /// `stop()` takes the sender to close the queue; the writer then drains
    /// and exits.
    chrome_tx: Option<std::sync::mpsc::SyncSender<String>>,
}

/// Bridges [`ChromeHostSink`] onto the real transport: Chrome frames are
/// queued to the dedicated stdout writer thread, MCP-client frames go to
/// that client's writer queue, and `log` mirrors `console.error` (`:45`) to
/// stderr. Nothing here awaits or performs I/O, so it is safe to build
/// inside a held `HostCore` lock — and the lock is never held across a
/// stdout write: if Chrome stops reading and the OS pipe buffer fills, only
/// the writer thread blocks, `stop()` can still take the lock and abort the
/// readers (previously this deadlocked permanently).
struct CoreSink<'a> {
    writers: &'a mut std::collections::HashMap<u32, Sender<Vec<u8>>>,
    chrome_tx: Option<&'a std::sync::mpsc::SyncSender<String>>,
}

impl ChromeHostSink for CoreSink<'_> {
    fn to_chrome(&mut self, json: &str) {
        // Legacy `process.stdout.write` is fire-and-forget into libuv's
        // queue. Mirror that: enqueue for the writer thread, and drop the
        // frame when the queue is full (Chrome stopped reading — the same
        // policy as `to_mcp_client`) or already closed by `stop()`.
        if let Some(tx) = self.chrome_tx {
            let _ = tx.try_send(json.to_owned());
        }
    }
    fn to_mcp_client(&mut self, client: u32, frame: &[u8]) {
        if let Some(tx) = self.writers.get(&client) {
            // `socket.write(buf)` on a live client; if the client already
            // disconnected its receiver is gone, or it is not draining, the
            // frame is dropped rather than queued without bound.
            let _ = tx.try_send(frame.to_vec());
        }
    }
    fn log(&mut self, line: &str) {
        eprintln!("[Claude Chrome Native Host] {line}");
    }
}

/// Shutdown handshake between [`ChromeHost::stop`] and the accept task.
///
/// `connect()` (Windows) and `accept()` (unix) take `&self` and are both
/// documented cancel-safe in tokio-1.53.2 (`net/windows/named_pipe.rs`,
/// `net/unix/listener.rs`: "no connection events have been lost"), so the accept
/// loop races them against `notified()` in a `select!` instead of polling on a
/// timer. `notify_one` stores a permit, so a wake that lands before the loop
/// reaches its `await` is not lost; the flag is what the loop actually branches
/// on, so repeated wakes stay correct.
#[derive(Clone, Default)]
struct ShutdownSignal {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl ShutdownSignal {
    fn fire(&self) {
        self.flag.store(true, AtomicOrdering::SeqCst);
        self.notify.notify_one();
    }
}

/// The result of a full `run` — which stdin outcome ended the pump, so the
/// caller can decide (with `stop` already done) whether to exit 0 or propagate.
#[derive(Debug)]
pub struct ChromeHostRun {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub end: ChromePumpEnd,
}

/// The native-host socket server. Owns the accept loop, the client map (via
/// [`ChromeMcpClients`]), and the socket name/lifecycle. `start`/`stop` mirror
/// `chromeNativeHost.ts:110-235`; the stdin pump between them is
/// [`run_stdio`](Self::run_stdio), driven by [`run`](Self::run).
pub struct ChromeHost {
    config: ChromeHostConfig,
    core: Arc<StdMutex<HostCore>>,
    shutdown: ShutdownSignal,
    accept_task: Option<tokio::task::JoinHandle<()>>,
    /// The stdout writer thread; joined (with a bounded drain wait) by
    /// `stop()`. See `HostCore::chrome_tx`.
    chrome_writer: Option<std::thread::JoinHandle<()>>,
    running: bool,
    bound_socket: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ChromeHost {
    /// `new ChromeNativeHost()` (`:62`). `chrome_out` is the writer Chrome reads
    /// (production: `std::io::stdout()`), injected so a test can capture the
    /// exact frames the accept loop and pump emit.
    pub fn new(config: ChromeHostConfig, chrome_out: impl std::io::Write + Send + 'static) -> Self {
        let (chrome_tx, chrome_rx) = std::sync::mpsc::sync_channel::<String>(64);
        // Dedicated stdout writer: blocking writes happen here, never under
        // the HostCore lock. The thread exits when every sender is dropped
        // (stop() takes HostCore's, host drop takes the rest), after
        // draining the queue.
        let chrome_writer = std::thread::Builder::new()
            .name("codeness-chrome-stdout".into())
            .spawn(move || {
                let mut out = chrome_out;
                while let Ok(json) = chrome_rx.recv() {
                    // A failed write drops the frame, mirroring legacy
                    // fire-and-forget stdout semantics.
                    let _ = send_chrome_message(&mut out, json.as_str());
                }
            })
            .expect("spawn chrome stdout writer thread");
        Self {
            config,
            core: Arc::new(StdMutex::new(HostCore {
                clients: ChromeMcpClients::new(),
                writers: std::collections::HashMap::new(),
                readers: std::collections::HashMap::new(),
                chrome_tx: Some(chrome_tx),
            })),
            shutdown: ShutdownSignal::default(),
            accept_task: None,
            chrome_writer: Some(chrome_writer),
            running: false,
            bound_socket: None,
        }
    }

    /// `isRunning()` (`:237`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// `getClientCount()` (`:241`).
    pub fn client_count(&self) -> usize {
        self.core.lock().expect("host core lock").clients.count()
    }

    /// The bound socket path/name, `None` before `start` and after `stop`.
    pub fn socket_path(&self) -> Option<&str> {
        self.bound_socket.as_deref()
    }

    /// `ChromeNativeHost.start()` (`:110-191`).
    ///
    /// Returns `Err` on the second-host case: the first bind is EXCLUSIVE, so a
    /// host whose pipe/socket name is already claimed fails before `running` is
    /// set — mirroring legacy, where the awaited `listen` rejects and
    /// `runChromeNativeHost` never reaches the read loop. Per the orchestrator's
    /// decision the `io::Error` is returned as-is (tokio's `PermissionDenied`,
    /// not Bun's `EADDRINUSE` — see the divergence note above).
    pub async fn start(&mut self) -> std::io::Result<()> {
        if self.running {
            return Ok(()); // `if (this.running) return` (:111)
        }
        let path = self.config.socket_path();

        let accept =
            spawn_accept(path.clone(), Arc::clone(&self.core), self.shutdown.clone()).await?;

        // `this.running = true` and resolve happen only after `listen` succeeds
        // (`:172-173`); the bind above is what can still fail.
        self.accept_task = Some(accept);
        self.running = true;
        self.bound_socket = Some(path.clone());
        Ok(())
    }

    /// Apply one framing outcome to the host; `Some(end)` means the pump stops.
    ///
    /// Single source for both stdin pumps, so the lock discipline and the
    /// preserved `InvalidLength` hang cannot drift between them.
    ///
    /// `now` is invoked ONLY for a dispatched frame (never for EOF or a bad
    /// length), and `handle_chrome_message` reads it only in its `ping` arm — so
    /// a clock with side effects is touched exactly as often as legacy's
    /// `Date.now()` is.
    fn apply_outcome<N: FnMut() -> f64>(
        &self,
        outcome: ChromeRead,
        now: &mut N,
    ) -> Option<ChromePumpEnd> {
        match outcome {
            ChromeRead::Frame(body) => {
                // Lock only for the synchronous dispatch:
                // `handle_chrome_message` forwards by sending into a writer
                // queue and never awaits, so this guard is short and cannot
                // deadlock against the accept task, which takes the same lock
                // only synchronously.
                //
                // The `&mut *` rebinding is load-bearing: through
                // `MutexGuard`'s `DerefMut` every field access looks like a
                // fresh borrow of the whole guard, so `&mut core.writers` and
                // `&core.clients` would conflict. On a plain `&mut HostCore`
                // they are disjoint fields.
                let core = &mut *self.core.lock().expect("host core lock");
                let mut sink = CoreSink {
                    writers: &mut core.writers,
                    chrome_tx: core.chrome_tx.as_ref(),
                };
                handle_chrome_message(&core.clients, &body, now(), &mut sink);
                None
            }
            ChromeRead::InvalidLength(length) => {
                // PRESERVED VERBATIM — do not "improve" this into a clean exit.
                // `:480-485` resolves the read (which ends the loop) and sends
                // Chrome NO frame; only `Invalid message length: N` is logged.
                // The orchestrator measured the real consequence: an MCP-sized
                // write arriving on this stdin declares a length of
                // 1,936,335,483 (> 1 MiB), legacy logs it, writes 0 bytes, and
                // stays alive (12 s observed). That silent hang is what a browser
                // sees today, so it is behaviour to reproduce, not to fix.
                let core = &mut *self.core.lock().expect("host core lock");
                let mut sink = CoreSink {
                    writers: &mut core.writers,
                    chrome_tx: core.chrome_tx.as_ref(),
                };
                sink.log(&format!("Invalid message length: {length}"));
                Some(ChromePumpEnd::InvalidLength(length))
            }
            ChromeRead::Disconnect => Some(ChromePumpEnd::Eof),
            // Both pumps only break on a non-NeedData outcome.
            ChromeRead::NeedData => unreachable!("pump drained NeedData"),
        }
    }

    /// The stdin loop of `runChromeNativeHost` (`:70-78`), driven by an injected
    /// chunk source so no test needs a real stdin. Each frame is handled under a
    /// short `HostCore` lock (never across an await), which is what lets the
    /// accept loop serve clients while the pump waits on the next chunk.
    ///
    /// `next_chunk` returning `None` is stdin `end`; the frame pump then breaks
    /// exactly as `pump_chrome_stdin` does.
    ///
    /// ## Why the entrypoint must use [`run_stdio_async`](Self::run_stdio_async)
    /// `next_chunk` here is SYNCHRONOUS (matching the already-tested
    /// [`pump_chrome_stdin`]), and the loop yields with `yield_now` between frames
    /// so a current-thread runtime still interleaves. That covers interleaving
    /// but NOT a blocking source: a `next_chunk` that blocks on a real stdin read
    /// starves the accept loop on a single-threaded runtime. This pump exists for
    /// tests and for a caller with a non-blocking source in hand; production goes
    /// through [`run_chrome_native_host`].
    pub async fn run_stdio<F, N>(&self, mut next_chunk: F, mut now: N) -> ChromePumpEnd
    where
        F: FnMut() -> Option<Vec<u8>>,
        N: FnMut() -> f64,
    {
        let mut reader = ChromeMessageReader::new();
        loop {
            // Give the accept loop and the per-client tasks a turn before
            // waiting on more stdin, so frames and connections interleave the
            // way they do in legacy's single-threaded loop.
            tokio::task::yield_now().await;
            // `read()` only touches `reader`, so no lock is needed to decide
            // whether more input is due.
            let outcome = loop {
                match reader.read() {
                    ChromeRead::NeedData => match next_chunk() {
                        Some(chunk) => reader.push_chunk(&chunk),
                        None => reader.close(),
                    },
                    arrived => break arrived,
                }
            };
            if let Some(end) = self.apply_outcome(outcome, &mut now) {
                return end;
            }
        }
    }

    /// [`run_stdio`](Self::run_stdio)'s async-stdin twin: reads Chrome's stdin
    /// through an [`AsyncRead`] instead of an injected closure. This is the form
    /// the entrypoint must use — the sync closure only interleaves via
    /// `yield_now`, whereas a real stdin here is *awaited*, so the accept loop and
    /// the per-client tasks run concurrently with a blocked stdin exactly as
    /// legacy's `process.stdin.on('data')` does. Returns once stdin EOFs (or a bad
    /// length ends the pump), the same two outcomes as the sync pump.
    pub async fn run_stdio_async<R, N>(&self, mut stdin: R, mut now: N) -> ChromePumpEnd
    where
        R: AsyncRead + Unpin,
        N: FnMut() -> f64,
    {
        let mut reader = ChromeMessageReader::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            // Drive the framing off the reader's own state, feeding it one await
            // at a time so no chunk is consumed that the reader did not ask for
            // (mirrors `pump_chrome_stdin`'s NeedData-only read rule).
            let outcome = loop {
                match reader.read() {
                    ChromeRead::NeedData => match stdin.read(&mut chunk).await {
                        // `end` (0 bytes) or a read error: legacy sets `closed`
                        // for BOTH (`:459`, `:465`), so either becomes EOF here.
                        Ok(0) | Err(_) => reader.close(),
                        Ok(n) => reader.push_chunk(&chunk[..n]),
                    },
                    arrived => break arrived,
                }
            };
            if let Some(end) = self.apply_outcome(outcome, &mut now) {
                return end;
            }
        }
    }

    /// `ChromeNativeHost.stop()` (`:193-235`), idempotent like `start`
    /// (`if (!this.running) return`, `:194`).
    ///
    /// Ordering matches legacy: destroy every client (drop their writer queues so
    /// the writer tasks end and the connection handles close), then close the
    /// server (signal + await the accept task, which drops the pending instance
    /// and releases the name), then — unix only — unlink the socket file and
    /// remove the directory if empty.
    ///
    /// Exported per the orchestrator's decision (3): the entrypoint arm owns
    /// teardown sequencing after a signal; [`run`](Self::run) also calls it at
    /// stdin EOF. It never exits the process — exit policy belongs to the arm.
    pub async fn stop(&mut self) {
        if !self.running {
            return;
        }
        // Destroy every MCP client (`client.socket.destroy()` + clear,
        // `:199-202`). Two drops per client, because one handle is refcounted by
        // both split halves: abort the reader (the only thing that releases a
        // task parked on `read()`), then run `finalize_client` for the
        // `mcp_disconnected` frame and the writer sender.
        //
        // DIVERGENCE, stderr only: legacy clears the Map synchronously and lets
        // the `close` events run afterwards, so its per-client log line computes
        // `Remaining clients: 0 - 1` = `-1`. Reusing the already-tested
        // `disconnect` here renders that as `0` (it saturates). The WIRE frame is
        // identical either way; only that parenthetical differs, and matching `-1`
        // would mean duplicating the client map's bookkeeping for a log number.
        {
            let guard = &mut *self.core.lock().expect("host core lock");
            for (_, handle) in guard.readers.drain() {
                handle.abort();
            }
            for id in guard.clients.ids().collect::<Vec<_>>() {
                finalize_client(guard, id);
            }
            guard.writers.clear();
            // Close the Chrome frame queue last (finalize_client above may
            // still enqueue disconnect frames): the writer thread drains
            // what remains and exits.
            guard.chrome_tx.take();
        }
        // Close the server (`server.close()`, `:205-210`).
        if let Some(task) = self.accept_task.take() {
            self.shutdown.fire();
            let _ = task.await;
        }
        // Bounded drain wait for the stdout writer: a healthy Chrome drains
        // instantly, but one that stopped reading must not hang stop() —
        // detach after the deadline and let process exit reap the thread.
        if let Some(writer) = self.chrome_writer.take() {
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !writer.is_finished() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            drop(writer);
        }
        // Windows named pipes are released with the server handle, so there is
        // no socket file to unlink or rmdir here (legacy's `:213-232` is the unix
        // arm, deleted with the non-Windows targets in round 120).
        self.bound_socket = None;
        self.running = false;
    }

    /// The whole of `runChromeNativeHost` (`:59-82`) on an injected async stdin:
    /// `start` -> [`run_stdio_async`](Self::run_stdio_async) -> `stop`. The free
    /// [`run_chrome_native_host`] is this with a fresh host; call this one when
    /// you already hold a `ChromeHost` (e.g. to `stop()` it separately).
    ///
    /// `stop` has already run by the time this returns. Exit policy stays with
    /// the arm: `Eof` is the clean disconnect, `InvalidLength` is the
    /// pathological-but-real silent-hang entry the orchestrator's memo describes.
    pub async fn run_async<R, N>(&mut self, stdin: R, now: N) -> std::io::Result<ChromeHostRun>
    where
        R: AsyncRead + Unpin,
        N: FnMut() -> f64,
    {
        self.start().await?;
        let end = self.run_stdio_async(stdin, now).await;
        self.stop().await;
        Ok(ChromeHostRun { end })
    }

    /// The sync-stdin twin of [`run_async`](Self::run_async), for a caller with a
    /// non-blocking chunk source (a test, or a channel already in hand).
    pub async fn run<F, N>(&mut self, next_chunk: F, now: N) -> std::io::Result<ChromeHostRun>
    where
        F: FnMut() -> Option<Vec<u8>>,
        N: FnMut() -> f64,
    {
        self.start().await?;
        let end = self.run_stdio(next_chunk, now).await;
        self.stop().await;
        Ok(ChromeHostRun { end })
    }
}

/// The whole of `runChromeNativeHost` (`:59-82`) as one awaitable call:
/// `start` -> stdin pump -> `stop`. This is the seam the entrypoint arm calls.
///
/// ## How to wire it
/// The arm owns the process-level decisions, so nothing here constructs a
/// runtime, reads `std::io::stdin`, or exits:
///   * `config` — pass [`ChromeHostConfig::current`] for the real machine, or
///     build one by hand. The username is deliberately a parameter: legacy's
///     `getUsername` prefers `os.userInfo().username`, which needs platform FFI
///     this lane does not add, so an arm wanting byte-exact `userInfo()`
///     behaviour can resolve it and pass it in (see [`ChromeHostConfig::current`]
///     for the env-var fallback actually implemented).
///   * `chrome_out` — `std::io::stdout()` in production.
///   * `stdin` — anything `AsyncRead`; `block_on_chrome_native_host` below shows
///     the blocking-stdin bridge if the arm has no async stdin to hand.
///   * `now` — `Date.now()`; only the `ping` arm reads it.
///
/// Returns once stdin EOFs or a bad length ends the pump, with `stop` already
/// run. The exit policy stays with the arm: `ChromePumpEnd::InvalidLength` is the
/// case whose legacy counterpart does NOT exit, so an arm that maps every
/// outcome to `exit(0)` changes behaviour the browser can observe.
pub async fn run_chrome_native_host<W, R, N>(
    config: ChromeHostConfig,
    chrome_out: W,
    stdin: R,
    now: N,
) -> std::io::Result<ChromeHostRun>
where
    W: std::io::Write + Send + 'static,
    R: AsyncRead + Unpin,
    N: FnMut() -> f64,
{
    ChromeHost::new(config, chrome_out)
        .run_async(stdin, now)
        .await
}

/// [`run_chrome_native_host`] for a synchronous caller with only a blocking
/// stdin: builds the runtime and bridges `std::io::stdin` through
/// `block_in_place`.
///
/// The runtime is multi-threaded ON PURPOSE. `block_in_place` requires it
/// (on a current-thread runtime it panics), and `tokio::io::stdin()` is not
/// usable here anyway — `io-std` is not among the features this workspace
/// declares, and adding one is not this lane's call. So the blocking read
/// happens on a worker the runtime can spare, while the accept loop and the
/// per-client tasks keep running on the others: one thread for the bridge, one
/// for the listener, which is why the count is 2.
pub fn block_on_chrome_native_host(config: ChromeHostConfig) -> std::io::Result<ChromeHostRun> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(16)
        .enable_all()
        .build()
        .map_err(std::io::Error::other)?;
    runtime.block_on(run_chrome_native_host(
        config,
        std::io::stdout(),
        BlockingStdin::default(),
        || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as f64)
                .unwrap_or(0.0)
        },
    ))
}

/// Chrome's stdin as an [`AsyncRead`] without tokio's `io-std` feature: each
/// `poll_read` performs one blocking `read` inside `block_in_place`, so the
/// calling worker is handed to the runtime rather than the whole thread frozen.
///
/// A zero-length read with a non-empty buffer is stdin EOF (legacy's `end`
/// event); a read error is reported as an error, which
/// [`run_stdio_async`](ChromeHost::run_stdio_async) treats the same way legacy's
/// separate `error` handler does.
#[derive(Default)]
pub struct BlockingStdin {
    /// Distinguishes "no bytes requested" from "EOF", which a plain `Ok(0)`
    /// cannot on its own.
    eof: bool,
}

impl AsyncRead for BlockingStdin {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.eof {
            return std::task::Poll::Ready(Ok(()));
        }
        if buf.remaining() == 0 {
            return std::task::Poll::Ready(Ok(()));
        }
        // `block_in_place` hands the current task's worker thread to the runtime
        // for the duration of the read, so the listener's tasks keep running on
        // the other workers. Read into a scratch buffer first, because the
        // `ReadBuf` slot cannot be borrowed across the closure boundary.
        //
        // EINTR retries INSIDE the blocking section: returning `Poll::Pending`
        // here would park the task with no waker registered (this reader is not
        // driver-backed), i.e. a permanent hang. `scratch` stays zeroed on a
        // partial-then-interrupted read, which is fine — the bytes were not
        // consumed.
        let want = buf.remaining();
        let mut scratch = vec![0u8; want];
        let read = tokio::task::block_in_place(|| {
            let mut stdin = std::io::stdin();
            loop {
                match std::io::Read::read(&mut stdin, &mut scratch) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    other => return other,
                }
            }
        });
        match read {
            Ok(0) => {
                self.eof = true;
                std::task::Poll::Ready(Ok(()))
            }
            Ok(n) => {
                // `n <= want <= buf.remaining()`, so `put_slice` cannot panic.
                buf.put_slice(&scratch[..n]);
                std::task::Poll::Ready(Ok(()))
            }
            Err(e) => std::task::Poll::Ready(Err(e)),
        }
    }
}

/// libuv's signal-0 probe, which is what `process.kill(pid, 0)` means here:
/// Windows `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` (any failure = gone).
/// It lives in [`crate::lifecycle`], which already settled the three-valued
/// `Unknown` question for leases; reusing its answer is deliberate rather than a
/// second FFI site. The caller's contract keeps `pid` in `1..=i32::MAX`, so the
/// cast is safe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn process_alive(pid: i64) -> bool {
    crate::lifecycle::process_probe(pid as u32).is_alive()
}

/// The accept loop. Legacy had a second (unix-socket) transport; that arm was
/// deleted with the non-Windows targets (round 120), leaving the named pipe.
#[cfg(windows)]
async fn spawn_accept(
    path: String,
    core: Arc<StdMutex<HostCore>>,
    shutdown: ShutdownSignal,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    use tokio::net::windows::named_pipe::ServerOptions;

    // EXCLUSIVE first bind: a claimed name must fail here (`EADDRINUSE` in
    // libuv, `PermissionDenied` raw=5 in tokio — see the divergence note). This
    // is what returns `Err` from `start()` for a second host. The follow-up
    // instances in the loop use DEFAULT options: measured on this host, a default
    // create alongside a live instance succeeds (a second pipe instance), so the
    // guard is exactly one-per-name-at-startup, which is libuv's rule.
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&path)?;
    Ok(tokio::spawn(accept_windows_loop(
        path, server, core, shutdown,
    )))
}

#[cfg(windows)]
async fn accept_windows_loop(
    path: String,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
    core: Arc<StdMutex<HostCore>>,
    shutdown: ShutdownSignal,
) {
    use tokio::net::windows::named_pipe::ServerOptions;

    // The pending instance lives in an `Option` so it can be MOVED into
    // `serve_connection` once connected: `connect()` borrows `&self`, and the
    // borrow has to end (at the `select!` statement) before the handle is moved.
    let mut pending = Some(server);
    loop {
        if shutdown.flag.load(AtomicOrdering::SeqCst) {
            break;
        }
        let Some(sock) = pending.take() else {
            break;
        };
        // `connect()` is documented cancel-safe ("no connection events have
        // been lost"), so racing it against the shutdown permit neither misses a
        // client nor needs a polling timer.
        let got_connection = tokio::select! {
            result = sock.connect() => result.is_ok(),
            _ = shutdown.notify.notified() => false,
        };
        if got_connection {
            // Create the NEXT pending instance BEFORE handing this one to its
            // task, so a connecting client never observes zero instances
            // (measured on this host: with none pending, `open()` fails
            // `NotFound`/raw 2).
            pending = ServerOptions::new().create(&path).ok();
            serve_connection(sock, &core);
            if pending.is_none() {
                // No follow-up instance is possible (name exhausted); stop
                // accepting rather than spin.
                break;
            }
        } else {
            // Not connected: put the still-pending instance back. Legacy keeps
            // its server `error` handler attached (`:176`) and the loop
            // continues, so a failed connect is not fatal here.
            pending = Some(sock);
        }
    }
    // Dropping `pending` releases the pipe name — the Windows analogue of the
    // `unlink` in `stop()` (measured: an exclusive rebind after every instance is
    // dropped succeeds).
}

/// `handleMcpClient` (`:354-433`) over a real connected stream: assign the id
/// and emit `mcp_connected` (via `ChromeMcpClients::connect`, the SAME code the
/// wire tests pinned), then run a reader and a writer over the split halves.
///
/// Both directions are needed because a byte pipe has no half-close: the reader
/// parks on `read()`, and the only thing that releases it is the task being
/// aborted (see [`HostCore::readers`] and why `poll_shutdown` does not help).
/// Teardown therefore aborts the reader AND drops the writer sender; the two
/// halves refcount one handle, so both must go for the connection to close.
fn serve_connection<S>(stream: S, core: &Arc<StdMutex<HostCore>>)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    // Claim the id + emit `mcp_connected` under one short lock (no await).
    let (id, rx) = {
        let guard = &mut *core.lock().expect("host core lock");
        let mut sink = CoreSink {
            writers: &mut guard.writers,
            chrome_tx: guard.chrome_tx.as_ref(),
        };
        let id = guard.clients.connect(&mut sink);
        let (tx, rx) = channel::<Vec<u8>>(CHROME_MCP_CLIENT_QUEUE);
        guard.writers.insert(id, tx);
        (id, rx)
    };

    let (rd, mut wr) = tokio::io::split(stream);
    // Writer task: drain the queue to the socket (legacy `socket.write` queues
    // and never blocks the loop; the channel mirrors that). It ends when its
    // sender is dropped — by [`finalize_client`] on either teardown path.
    tokio::spawn(async move {
        let mut rx = rx;
        while let Some(bytes) = rx.recv().await {
            if wr.write_all(&bytes).await.is_err() {
                break;
            }
            let _ = wr.flush().await;
        }
    });

    // Reader task: pump socket bytes into `handle_socket_data` (the already-tested
    // framing) under a short lock per chunk. A `Some(length)` return is the frame
    // legacy called `socket.destroy()` on, so the reader breaks and finalizes.
    let core_r = Arc::clone(core);
    let reader = tokio::spawn(async move {
        let mut rd = rd;
        let mut buf = vec![0u8; 8192];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let kill = {
                        let guard = &mut *core_r.lock().expect("host core lock");
                        let mut sink = CoreSink {
                            writers: &mut guard.writers,
                            chrome_tx: guard.chrome_tx.as_ref(),
                        };
                        let kill = guard
                            .clients
                            .handle_socket_data(id, &buf[..n], &mut sink)
                            .is_some();
                        kill
                    };
                    if kill {
                        break;
                    }
                }
            }
        }
        // Voluntary exit (EOF, error, or destroy): run the `close` handler.
        let guard = &mut *core_r.lock().expect("host core lock");
        finalize_client(guard, id);
    });
    // Register the reader's abort handle so `stop()` can release it if it is
    // still parked when the host shuts down. Prune finished handles first (the
    // narrow window where a prior reader exited before its entry was pruned);
    // then insert. If THIS reader already finished, the entry is a stale handle
    // for a dead task: harmless (ids are never reused) and pruned next accept.
    let guard = &mut *core.lock().expect("host core lock");
    reap_finished_readers(guard);
    guard.readers.insert(id, reader.abort_handle());
}

/// The `socket.on('close')` handler (`:420-432`) plus the resource drops the real
/// socket close implies: emit `mcp_disconnected` (once — guarded on the client
/// still being tracked, so the destroy and EOF paths cannot double-send) and drop
/// this client's writer sender, which ends the writer task and releases its half
/// of the split handle.
///
/// It does NOT abort the reader: a task cannot cancel itself, and the voluntary
/// path is already exiting. `stop()` aborts a reader that is still parked, which
/// is the only way to release the connection then (see [`HostCore::readers`]).
fn finalize_client(core: &mut HostCore, id: u32) {
    if core.clients.ids().any(|other| other == id) {
        let mut sink = CoreSink {
            writers: &mut core.writers,
            chrome_tx: core.chrome_tx.as_ref(),
        };
        core.clients.disconnect(id, &mut sink);
    }
    core.writers.remove(&id);
    core.readers.remove(&id);
}

/// Drop abort handles whose reader task has finished.
///
/// A voluntary exit removes its own entry (the reader calls
/// [`finalize_client`], which does the removal), so this only has to catch the
/// narrow window where a reader finished between its `connect()` returning and
/// its handle being registered. Running it on the accept path keeps `readers`
/// bounded without a timer waking an idle host.
fn reap_finished_readers(core: &mut HostCore) {
    core.readers.retain(|_, handle| !handle.is_finished());
}

// ---------------------------------------------------------------------------
// JS-faithful JSON value layer
// ---------------------------------------------------------------------------

//
// `chromeNativeHost.ts` routes every JSON call through `slowOperations.ts`
// (`jsonStringify` is a plain `JSON.stringify(value, replacer, space)`), and
// three of those sites re-emit a *foreign* value: the inbound message is
// parsed with a zod `.passthrough()` schema and the resulting object is
// serialized again with one key removed (`tool_response` at :300, `notification`
// at :322, `tool_request.params` at :404). Parse -> model -> re-serialize over
// data this process does not author is exactly the shape that needs a value
// model, and `serde_json::Value` provably is not one (measured in
// docs/rust-rewrite/CHROME_MERGE_DECISION.md): `Map` is a BTreeMap without
// `preserve_order`, so `{"b":1,"a":2}` comes back as `{"a":2,"b":1}`; `-0`
// renders as `-0.0` (two bytes longer); and `1e400` is a hard parse error where
// `JSON.stringify(JSON.parse("1e400"))` yields `null`.
//
// This layer is ported from the clone's `rust/claude_in_chrome.rs` (patch
// 0016) with two deliberate corrections, each pinned by a test below, because
// the clone's version is *not* byte-identical to V8:
//
// * Strings are UTF-16 code units (`Vec<u16>`), not Rust `String`. A JS string
//   can hold a lone surrogate and `JSON.stringify` re-emits it as `\udXXX`
//   (verified with bun against `"a\u{d800}b\u{dc00}c"` and `"\udfff"`); the
//   clone replaced lone surrogates with U+FFFD, which changes the bytes.
// * Object keys follow the ECMAScript exotic ordering: array-index-like keys
//   (canonical decimal in `0..=4294967294`) sort first, ascending, ahead of
//   insertion order. The clone kept pure insertion order, so a foreign
//   `{"a":0,"42":1}` round-tripped into the wrong member order.
//
// `JSON.parse` uses UTF-16 code units per unit, i.e. each `\uXXXX` escape
// pushes exactly one unit, so a high/low pair reassembles and a lone unit
// survives — no surrogate special-casing in either direction.
//
// The serializer is hand-written because the crate has no `preserve_order`
// serde feature and this module may not add a dependency.

// No `#[allow(dead_code)]` anywhere in this layer, deliberately. The
// `--chrome-native-host` entrypoint now reaches it through
// `block_on_chrome_native_host` (`main.rs:628-637`), and
// `tests/chrome_native_host_fixture.rs` pins that wiring. The historical
// `cargo check` warning count (16) was measured before that wiring and is kept
// only as a record of the unreachable era, not a current measurement. Helpers
// that `commands.rs` still does not call stay checked rather than being gated
// module-wide; if the noise becomes unacceptable, gate per item, never per
// module, so an item that does get a caller cannot silently stop being checked.

/// A parsed JSON value with JS semantics: strings are UTF-16 units, object
/// members keep JS property order (index keys first, then insertion order).
#[derive(Debug, Clone, PartialEq)]
pub enum JsValue {
    Null,
    Bool(bool),
    Number(f64),
    /// UTF-16 code units — the shape a JS string actually has, which lets a
    /// lone surrogate survive a parse -> stringify round trip.
    Str(Vec<u16>),
    Array(Vec<JsValue>),
    /// `(key, value)` pairs in JS property order. Keys are UTF-16 units too.
    Object(Vec<(Vec<u16>, JsValue)>),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl JsValue {
    /// A Rust `&str` as a JS string (surrogate pairs are split into units, the
    /// way V8 stores a non-BMP character).
    pub fn string(text: &str) -> Self {
        JsValue::Str(text.encode_utf16().collect())
    }

    /// Convert a `serde_json::Value` into the JS model.
    ///
    /// Numbers go through `f64` because that is JS's only numeric type (a
    /// `u64` above 2^53 rounds exactly as `JSON.parse` would). Object members
    /// are inserted through the same `CreateDataProperty` rule `js_parse` uses,
    /// so integer-like keys come first in ascending order and the rest keep
    /// the `serde_json` map's insertion order (`preserve_order`).
    pub fn from_serde(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => JsValue::Null,
            serde_json::Value::Bool(flag) => JsValue::Bool(*flag),
            serde_json::Value::Number(number) => {
                JsValue::Number(number.as_f64().unwrap_or(f64::NAN))
            }
            serde_json::Value::String(text) => JsValue::string(text),
            serde_json::Value::Array(items) => {
                JsValue::Array(items.iter().map(JsValue::from_serde).collect())
            }
            serde_json::Value::Object(map) => {
                let mut entries = Vec::with_capacity(map.len());
                for (key, value) in map {
                    js_object_insert(
                        &mut entries,
                        key.encode_utf16().collect(),
                        JsValue::from_serde(value),
                    );
                }
                JsValue::Object(entries)
            }
        }
    }

    /// Property access on an object (`value.key`); `None` mirrors JS
    /// `undefined` (missing key or non-object receiver).
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        let units: Vec<u16> = key.encode_utf16().collect();
        match self {
            JsValue::Object(entries) => entries.iter().find(|(k, _)| *k == units).map(|(_, v)| v),
            _ => None,
        }
    }

    /// The string's UTF-8 form with unpaired surrogates replaced by U+FFFD
    /// (`String::from_utf16_lossy`). Lossy by construction: a Rust `String`
    /// cannot hold what a JS string can. Use [`JsValue::as_units`] when the
    /// exact code units matter.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(&self) -> Option<String> {
        self.as_units().map(|u| String::from_utf16_lossy(u))
    }

    pub fn as_units(&self) -> Option<&[u16]> {
        match self {
            JsValue::Str(u) => Some(u),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            JsValue::Number(x) => Some(*x),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<JsValue>> {
        match self {
            JsValue::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&Vec<(Vec<u16>, JsValue)>> {
        match self {
            JsValue::Object(entries) => Some(entries),
            _ => None,
        }
    }
}

/// `Number::toString(x)` — what `String(n)` and the ECMAScript
/// `Number::to_string` step of `JSON.stringify` produce. Rules (§22.1.1.2.1):
/// shortest round-trip digits; plain integer form while `1e-6 <= |x| < 1e21`
/// and the value is an integer; plain decimal with a leading `0.` for the
/// sub-unit range above `1e-7`; exponential form with an explicit sign
/// otherwise. Non-finite values print `NaN` / `Infinity` / `-Infinity` —
/// `JSON.stringify` maps those to `null`, which is the serializer's job, not
/// this function's.
pub fn js_number_to_string(x: f64) -> String {
    if x == 0.0 {
        // Covers -0.0: `String(-0)` and `JSON.stringify(-0)` are both "0".
        return "0".to_string();
    }
    if x.is_nan() {
        return "NaN".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    // Rust's `{:e}` emits shortest round-trip digits like V8 (both are correctly
    // rounded), so only the choice of layout has to be ported.
    let s = format!("{x:e}");
    let (mant, exp_str) = match s.split_once('e') {
        Some(parts) => parts,
        None => return s, // unreachable for a finite value; defensive
    };
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let negative = mant.starts_with('-');
    let mant = mant.strip_prefix('-').unwrap_or(mant);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    // `n` is the position of the decimal point relative to the digit string:
    // value == 0.d1d2... * 10^n in the spec's m/e framing.
    let n = exp + 1;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let e2 = n - 1;
        out.push(if e2 >= 0 { '+' } else { '-' });
        out.push_str(&e2.abs().to_string());
    }
    out
}

/// `QuoteJSONString(string)` from the JSON spec: `"`, `\` and the six named
/// escapes; every other C0 control as `\u00XX` with lowercase hex; DEL, U+0085,
/// U+2028 and U+FEFF pass through raw (all four verified against bun).
/// Unpaired surrogates are emitted as `\udXXX`, matching V8's re-emit.
pub fn js_escape_string_into(units: &[u16], out: &mut String) {
    out.push('"');
    let mut i = 0;
    while i < units.len() {
        let unit = units[i];
        let named = match unit {
            0x22 => Some("\\\""),
            0x5c => Some("\\\\"),
            0x08 => Some("\\b"),
            0x09 => Some("\\t"),
            0x0a => Some("\\n"),
            0x0c => Some("\\f"),
            0x0d => Some("\\r"),
            _ => None,
        };
        if let Some(escape) = named {
            out.push_str(escape);
            i += 1;
            continue;
        }
        if unit < 0x20 {
            out.push_str(&format!("\\u{unit:04x}"));
            i += 1;
            continue;
        }
        if (0xd800..=0xdbff).contains(&unit) {
            let low = units.get(i + 1).copied();
            if let Some(lo) = low {
                if (0xdc00..=0xdfff).contains(&lo) {
                    let cp =
                        0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(lo) - 0xdc00);
                    // A valid pair prints as the character itself.
                    out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                    i += 2;
                    continue;
                }
            }
            out.push_str(&format!("\\u{unit:04x}"));
            i += 1;
            continue;
        }
        if (0xdc00..=0xdfff).contains(&unit) {
            out.push_str(&format!("\\u{unit:04x}"));
            i += 1;
            continue;
        }
        out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'));
        i += 1;
    }
    out.push('"');
}

/// Convenience over [`js_escape_string_into`] for a key or value the caller
/// holds as a Rust `&str`. The native host needs this: seven of its eleven
/// `jsonStringify` sites are hand-built literals (`{"type":"status_response",…}`)
/// whose keys this process authors, while the values interleaved with them are
/// foreign. The remaining four are not literals — `:301`, `:323` and `:404` are
/// the parse → model → re-serialize round trips that need the full [`JsValue`]
/// path, and `:37` stringifies a caller-supplied `args` array. (Site counts are
/// measured — grep `jsonStringify(` / `jsonParse(` over `chromeNativeHost.ts`
/// gives 11 and 2 — not copied from CHROME_MERGE_DECISION.md, whose "five other
/// calls … are hand-built literals" enumerates seven line numbers instead.)
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_escape_str(text: &str, out: &mut String) {
    let units: Vec<u16> = text.encode_utf16().collect();
    js_escape_string_into(&units, out);
}

/// `JSON.stringify(value)` for the no-replacer case: the only shape
/// `chromeNativeHost.ts` uses on the wire. Non-finite numbers become `null`,
/// as `SerializeJSONNumber` requires.
pub fn js_stringify(v: &JsValue) -> String {
    let mut out = String::new();
    js_stringify_into(v, &mut out);
    out
}

fn js_stringify_into(v: &JsValue, out: &mut String) {
    match v {
        JsValue::Null => out.push_str("null"),
        JsValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsValue::Number(x) => {
            if x.is_finite() {
                out.push_str(&js_number_to_string(*x));
            } else {
                out.push_str("null");
            }
        }
        JsValue::Str(units) => js_escape_string_into(units, out),
        JsValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                js_stringify_into(item, out);
            }
            out.push(']');
        }
        JsValue::Object(entries) => {
            out.push('{');
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                js_escape_string_into(k, out);
                out.push(':');
                js_stringify_into(val, out);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(value, null, indent)` — the indented form. The one call site
/// that needs it is `setup.ts:215`, `jsonStringify(manifest, null, 2)`.
pub fn js_stringify_pretty(v: &JsValue, indent: usize) -> String {
    let mut out = String::new();
    js_stringify_pretty_into(v, &mut out, 0, indent);
    out
}

fn js_stringify_pretty_into(v: &JsValue, out: &mut String, level: usize, indent: usize) {
    match v {
        JsValue::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, (level + 1) * indent);
                js_stringify_pretty_into(item, out, level + 1, indent);
            }
            out.push('\n');
            push_indent(out, level * indent);
            out.push(']');
        }
        JsValue::Object(entries) if !entries.is_empty() => {
            out.push_str("{\n");
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, (level + 1) * indent);
                js_escape_string_into(k, out);
                out.push_str(": ");
                js_stringify_pretty_into(val, out, level + 1, indent);
            }
            out.push('\n');
            push_indent(out, level * indent);
            out.push('}');
        }
        other => js_stringify_into(other, out),
    }
}

fn push_indent(out: &mut String, width: usize) {
    for _ in 0..width {
        out.push(' ');
    }
}

/// `IsArrayIndex(P)` — canonical decimal integer in `0..=2^32-2`. `4294967295`
/// is excluded (that is `2^32-1`, above `IntegerIndexMax`), and `01`/`000` are
/// excluded because the form is not canonical. Both verified against bun.
fn array_index(units: &[u16]) -> Option<u32> {
    if units.is_empty() || units.len() > 10 {
        return None;
    }
    let first = units[0];
    if first == b'0' as u16 {
        return (units.len() == 1).then_some(0);
    }
    if !(b'1' as u16..=b'9' as u16).contains(&first) {
        return None;
    }
    let mut value: u64 = 0;
    for unit in units {
        let digit = u64::from(*unit).checked_sub(u64::from(b'0' as u16))?;
        if digit > 9 {
            return None;
        }
        value = value * 10 + digit;
    }
    if value <= 4_294_967_294 {
        Some(value as u32)
    } else {
        None
    }
}

/// `CreateDataPropertyOrThrow` for a JSON object literal: array-index keys are
/// ordered first and ascending, every other key keeps its first insertion
/// position, and a duplicate overwrites the value in place (so
/// `{"a":1,"b":2,"a":3}` -> `{"a":3,"b":2}` and
/// `{"b":1,"2":2,"a":3,"2":4}` -> `{"2":4,"b":1,"a":3}`).
fn js_object_insert(entries: &mut Vec<(Vec<u16>, JsValue)>, key: Vec<u16>, value: JsValue) {
    if let Some(index) = array_index(&key) {
        let mut slot = 0;
        while slot < entries.len() {
            match array_index(&entries[slot].0) {
                Some(existing) if existing == index => {
                    entries[slot].1 = value;
                    return;
                }
                Some(existing) if existing < index => slot += 1,
                // First key that is not a smaller index: either a larger index
                // or a non-index key, and the new index belongs before it.
                _ => break,
            }
        }
        entries.insert(slot, (key, value));
        return;
    }
    if let Some(entry) = entries.iter_mut().find(|(k, _)| *k == key) {
        entry.1 = value;
        return;
    }
    entries.push((key, value));
}

#[derive(Debug, Clone, PartialEq)]
pub struct JsParseError {
    pub pos: usize,
    pub msg: &'static str,
}

/// Keep a hostile local client from recursing without bound through the
/// hand-written parser. Tool requests are shallow; 128 levels leaves ample
/// room for ordinary MCP payloads.
const JS_MAX_NESTING_DEPTH: usize = 128;

/// `JSON.parse` (strict RFC 8259 grammar: whitespace is exactly space/tab/LF/CR,
/// no trailing commas, no leading `+`, no `.5`, no `01`, no control characters
/// inside a string). Every rejected shape below is a golden case, so the error
/// is at least raised on the same inputs V8 raises on; the *text* of the
/// message is ours, matching this module's documented limit that engine error
/// strings are data, not a contract.
pub fn js_parse(input: &str) -> Result<JsValue, JsParseError> {
    let chars: Vec<char> = input.chars().collect();
    let mut p = JsParser {
        chars,
        pos: 0,
        depth: 0,
    };
    p.skip_ws();
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.chars.len() {
        return Err(p.err("Unexpected non-whitespace after JSON value"));
    }
    Ok(v)
}

struct JsParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl JsParser {
    fn err(&self, msg: &'static str) -> JsParseError {
        JsParseError { pos: self.pos, msg }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self) -> Result<JsValue, JsParseError> {
        if self.depth >= JS_MAX_NESTING_DEPTH {
            return Err(self.err("JSON nesting exceeds the maximum depth"));
        }
        match self.peek() {
            Some('{') => {
                self.depth += 1;
                let value = self.parse_object();
                self.depth -= 1;
                value
            }
            Some('[') => {
                self.depth += 1;
                let value = self.parse_array();
                self.depth -= 1;
                value
            }
            Some('"') => Ok(JsValue::Str(self.parse_string()?)),
            Some('t') => self.parse_lit("true", JsValue::Bool(true)),
            Some('f') => self.parse_lit("false", JsValue::Bool(false)),
            Some('n') => self.parse_lit("null", JsValue::Null),
            Some('-') | Some('0'..='9') => self.parse_number(),
            _ => Err(self.err("Unexpected token in JSON")),
        }
    }

    fn parse_lit(&mut self, lit: &str, value: JsValue) -> Result<JsValue, JsParseError> {
        for expected in lit.chars() {
            if self.peek() != Some(expected) {
                return Err(self.err("Unexpected token in JSON"));
            }
            self.pos += 1;
        }
        Ok(value)
    }

    fn parse_object(&mut self) -> Result<JsValue, JsParseError> {
        self.pos += 1; // '{'
        let mut entries: Vec<(Vec<u16>, JsValue)> = Vec::new();
        self.skip_ws();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Ok(JsValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(self.err("Expected property name or '}' in JSON"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(self.err("Expected ':' after property name in JSON"));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value()?;
            js_object_insert(&mut entries, key, value);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some('}') => {
                    self.pos += 1;
                    return Ok(JsValue::Object(entries));
                }
                _ => return Err(self.err("Expected ',' or '}' after property value in JSON")),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsValue, JsParseError> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Ok(JsValue::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                Some(']') => {
                    self.pos += 1;
                    return Ok(JsValue::Array(items));
                }
                _ => return Err(self.err("Expected ',' or ']' after array element in JSON")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<Vec<u16>, JsParseError> {
        self.pos += 1; // '"'
        let mut out: Vec<u16> = Vec::new();
        loop {
            let c = match self.peek() {
                Some(c) => c,
                None => return Err(self.err("Unterminated string in JSON")),
            };
            self.pos += 1;
            match c {
                '"' => return Ok(out),
                '\\' => {
                    let esc = match self.peek() {
                        Some(e) => e,
                        None => return Err(self.err("Unterminated escape in JSON string")),
                    };
                    self.pos += 1;
                    match esc {
                        '"' => out.push(0x22),
                        '\\' => out.push(0x5c),
                        '/' => out.push(0x2f),
                        'b' => out.push(0x08),
                        'f' => out.push(0x0c),
                        'n' => out.push(0x0a),
                        'r' => out.push(0x0d),
                        't' => out.push(0x09),
                        'u' => {
                            // One escape == one code unit, exactly like V8, so a
                            // surrogate pair reassembles and a lone unit stays
                            // lone without any special case.
                            out.push(self.parse_hex4()?);
                        }
                        _ => return Err(self.err("Bad escaped character in JSON string")),
                    }
                }
                c if (c as u32) < 0x20 => {
                    return Err(self.err("Bad control character in JSON string"));
                }
                c => {
                    // A non-BMP character in the source text is a surrogate pair
                    // in V8's UTF-16 view, so record both units. A `char` can
                    // never itself be a surrogate, so this never fabricates one.
                    let cp = c as u32;
                    if cp <= 0xFFFF {
                        out.push(cp as u16);
                    } else {
                        let v = cp - 0x1_0000;
                        out.push((0xD800 + (v >> 10)) as u16);
                        out.push((0xDC00 + (v & 0x3FF)) as u16);
                    }
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, JsParseError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let c = match self.peek() {
                Some(c) => c,
                None => return Err(self.err("Unterminated unicode escape in JSON string")),
            };
            let digit = match c.to_digit(16) {
                Some(d) => d,
                None => return Err(self.err("Bad unicode escape in JSON string")),
            };
            self.pos += 1;
            value = value * 16 + digit;
        }
        Ok(value as u16)
    }

    fn parse_number(&mut self) -> Result<JsValue, JsParseError> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        match self.peek() {
            Some('0') => self.pos += 1,
            Some(c) if c.is_ascii_digit() => {
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err(self.err("Unexpected token in JSON number")),
        }
        if self.peek() == Some('.') {
            self.pos += 1;
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.err("Missing digits after '.' in JSON number"));
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('+') | Some('-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return Err(self.err("Missing digits in JSON number exponent"));
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        // JSON.parse rounds the literal to the nearest double (V8 and Rust both
        // parse correctly rounded); an out-of-range literal overflows to
        // Infinity, which the serializer then prints as `null`.
        match text.parse::<f64>() {
            Ok(x) => Ok(JsValue::Number(x)),
            Err(_) => Err(self.err("Unexpected token in JSON number")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> PathBuf {
        PathBuf::from("C:/base")
    }

    fn normalized(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn detection_order_is_the_documented_priority() {
        // common.ts:219-227 and setupPortable.ts:38-46 agree; the parity is
        // deliberate (the second file's comment says "must match").
        assert_eq!(
            BROWSER_DETECTION_ORDER
                .iter()
                .map(|b| b.as_str())
                .collect::<Vec<_>>(),
            vec![
                "chrome", "brave", "arc", "edge", "chromium", "vivaldi", "opera"
            ]
        );
        assert_eq!(
            CHROMIUM_BROWSERS
                .iter()
                .map(|c| c.browser)
                .collect::<Vec<_>>(),
            BROWSER_DETECTION_ORDER.to_vec(),
            "the table is in detection order, so a zip of the two is meaningful"
        );
    }

    #[test]
    fn browser_names_are_the_union_members() {
        // Every `ChromiumBrowser` union member name, asserted per variant so a
        // rename can't slip through the vector below.
        assert_eq!(ChromiumBrowser::Chrome.as_str(), "chrome");
        assert_eq!(ChromiumBrowser::Brave.as_str(), "brave");
        assert_eq!(ChromiumBrowser::Arc.as_str(), "arc");
        assert_eq!(ChromiumBrowser::Chromium.as_str(), "chromium");
        assert_eq!(ChromiumBrowser::Edge.as_str(), "edge");
        assert_eq!(ChromiumBrowser::Vivaldi.as_str(), "vivaldi");
        assert_eq!(ChromiumBrowser::Opera.as_str(), "opera");

        // `config.name` in DETECTION order. Proven by
        // `.tmp-vim-probe/chrome-oracle.ts` -> `names_in_detection_order`:
        //   ["Google Chrome","Brave","Arc","Microsoft Edge","Chromium",
        //    "Vivaldi","Opera"]
        // NOTE the deliberate mismatch with `names_in_table_key_order` from the
        // same probe, which is [...,"Chromium","Microsoft Edge",...]. The
        // `ChromiumBrowser` union and the `CHROMIUM_BROWSERS` Record literal both
        // declare chromium before edge, but `BROWSER_DETECTION_ORDER`
        // (common.ts:219-227) declares edge 4th and chromium 5th, and NO legacy
        // consumer ever walks the record's keys — `getAllBrowserDataPaths`,
        // `getAllBrowserDataPathsPortable`, `getAllNativeMessagingHostsDirs`,
        // `getAllWindowsRegistryKeys` and `detectAvailableBrowser` all index the
        // record while looping `BROWSER_DETECTION_ORDER`. The probe confirms it:
        // `registry_key_order` and `data_path_browser_order_win32` both come back
        // edge-4th. So detection order is the only order with observable
        // consequences, and it is what this vector pins.
        assert_eq!(
            BROWSER_DETECTION_ORDER
                .iter()
                .map(|b| browser_config(*b).display_name)
                .collect::<Vec<_>>(),
            vec![
                "Google Chrome",
                "Brave",
                "Arc",
                "Microsoft Edge",
                "Chromium",
                "Vivaldi",
                "Opera"
            ]
        );
    }

    #[test]
    fn windows_paths_use_the_app_data_base_and_opera_uses_roaming() {
        let paths = all_browser_data_paths(ChromePlatform::Windows, &home());
        let by_browser: std::collections::HashMap<_, _> = paths
            .into_iter()
            .map(|(b, p)| (b, normalized(&p)))
            .collect();
        assert_eq!(by_browser.len(), 7);
        assert_eq!(
            by_browser[&ChromiumBrowser::Chrome],
            format!(
                "{}/AppData/Local/Google/Chrome/User Data",
                normalized(&home())
            )
        );
        assert_eq!(
            by_browser[&ChromiumBrowser::Edge],
            format!(
                "{}/AppData/Local/Microsoft/Edge/User Data",
                normalized(&home())
            )
        );
        assert_eq!(
            by_browser[&ChromiumBrowser::Opera],
            format!(
                "{}/AppData/Roaming/Opera Software/Opera Stable",
                normalized(&home())
            ),
            "the only useRoaming row"
        );
    }

    #[test]
    fn native_messaging_dirs_are_empty_on_windows() {
        assert!(all_native_messaging_hosts_dirs(ChromePlatform::Windows, &home()).is_empty());
    }

    #[test]
    fn windows_registry_keys_cover_all_seven_browsers() {
        let keys = all_windows_registry_keys();
        assert_eq!(keys.len(), 7);
        let map: std::collections::HashMap<_, _> = keys.into_iter().collect();
        assert_eq!(
            map[&ChromiumBrowser::Chrome],
            "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Brave],
            "HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Arc],
            "HKCU\\Software\\ArcBrowser\\Arc\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Vivaldi],
            "HKCU\\Software\\Vivaldi\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Opera],
            "HKCU\\Software\\Opera Software\\Opera Stable\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Edge],
            "HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts"
        );
        assert_eq!(
            map[&ChromiumBrowser::Chromium],
            "HKCU\\Software\\Chromium\\NativeMessagingHosts"
        );
    }

    #[test]
    fn extension_ids_split_on_user_type() {
        assert_eq!(extension_ids(false), vec![PROD_EXTENSION_ID]);
        assert_eq!(
            extension_ids(true),
            vec![PROD_EXTENSION_ID, DEV_EXTENSION_ID, ANT_EXTENSION_ID]
        );
        // Chrome CRX ids: 32 chars from the alphabet `a-p`, NOT hex.
        //
        // ASSERTION CORRECTED BY PROBE. The original line here was
        // `id.chars().all(|c| c.is_ascii_hexdigit())` under the comment "32-hex
        // ids, as Chrome generates them". That is false about the legacy
        // constants, and `.tmp-vim-probe/chrome-oracle.ts` proves it by asking
        // the legacy scanner itself: it lays these three literals down as
        // `Default/Extensions/<id>` directories in a tempdir, runs the real
        // `detectExtensionInstallationPortable`, and the returned id in its log
        // line is byte-identical — "[Claude in Chrome] Extension
        // fcoeoabgfenejglbffodgkkbkcdhcgfn found in chrome Default",
        // `isInstalled: true`. The same probe reports for each id
        // `asciiHexdigit: false`, `crxAtoP: true`, with the offending characters
        // listed (`ghjklno`, `ghijklmnp`, `ghijklmnop`). CRX ids are a SHA-256
        // hex digest with each nibble 0-f remapped to a-p, which is exactly why
        // letters above `f` are normal here. The string VALUES were already
        // correct (they match `setupPortable.ts:9/11/12` and the inlined copies
        // at `setup.ts:205-209`); only the property asserted of them was wrong,
        // so the id constants are untouched.
        for id in extension_ids(true) {
            assert_eq!(id.len(), 32);
            assert!(
                id.chars().all(|c| ('a'..='p').contains(&c)),
                "{id} is not a CRX id"
            );
            assert!(
                !id.chars().any(|c| c > 'p'),
                "{id}: CRX ids never use letters past p"
            );
        }
    }

    #[test]
    fn profile_dir_filter_requires_the_exact_default_or_the_profile_prefix() {
        assert!(is_browser_profile_dir("Default"));
        assert!(is_browser_profile_dir("Profile 1"));
        assert!(is_browser_profile_dir("Profile Work"));
        assert!(!is_browser_profile_dir("Profiles"), "needs the space");
        assert!(!is_browser_profile_dir("ProfileX"));
        assert!(!is_browser_profile_dir("default"), "case-sensitive");
        assert!(!is_browser_profile_dir("Default "));
        assert!(!is_browser_profile_dir("System Profile 1"));
    }

    #[test]
    fn extension_scan_walks_browsers_then_profiles_then_ids() {
        let paths = vec![
            (ChromiumBrowser::Chrome, PathBuf::from("/chrome")),
            (ChromiumBrowser::Brave, PathBuf::from("/brave")),
        ];
        // Chrome has Default + Profile 1, the extension only in Profile 1.
        let profiles = |path: &Path| -> ProbeResult<Vec<String>> {
            match path.to_string_lossy().as_ref() {
                "/chrome" => ProbeResult::Found(vec![
                    "Default".into(),
                    "Profile 1".into(),
                    "Profiles".into(),
                    "notdir".into(),
                ]),
                _ => ProbeResult::Inaccessible,
            }
        };
        let extensions = |path: &Path| -> ProbeResult<()> {
            if path
                .to_string_lossy()
                .ends_with(&format!("/chrome/Profile 1/Extensions/{PROD_EXTENSION_ID}"))
            {
                ProbeResult::Found(())
            } else {
                ProbeResult::Inaccessible
            }
        };
        let scan = detect_extension_installation(&paths, profiles, extensions, false).unwrap();
        assert!(scan.is_installed);
        assert_eq!(scan.browser, Some(ChromiumBrowser::Chrome));
    }

    #[test]
    fn extension_scan_short_circuits_on_the_first_hit() {
        // Both browsers have it; the earlier one in the list must win.
        let paths = vec![
            (ChromiumBrowser::Brave, PathBuf::from("/brave")),
            (ChromiumBrowser::Chrome, PathBuf::from("/chrome")),
        ];
        let mut visited: Vec<String> = Vec::new();
        let scan = detect_extension_installation(
            &paths,
            |p| {
                visited.push(p.to_string_lossy().into_owned());
                ProbeResult::Found(vec!["Default".into()])
            },
            |_| ProbeResult::Found(()),
            false,
        )
        .unwrap();
        assert_eq!(scan.browser, Some(ChromiumBrowser::Brave));
        assert_eq!(visited.len(), 1, "the second browser is never listed");
    }

    #[test]
    fn an_inaccessible_browser_root_is_skipped_but_other_errors_abort() {
        let paths = vec![
            (ChromiumBrowser::Chrome, PathBuf::from("/missing")),
            (ChromiumBrowser::Edge, PathBuf::from("/edge")),
        ];
        let profiles = |path: &Path| -> ProbeResult<Vec<String>> {
            match path.to_string_lossy().as_ref() {
                "/missing" => ProbeResult::Inaccessible,
                _ => ProbeResult::Found(vec!["Default".into()]),
            }
        };
        let scan = detect_extension_installation(
            &paths,
            profiles,
            |p| {
                if p.to_string_lossy().starts_with("/edge") {
                    ProbeResult::Found(())
                } else {
                    ProbeResult::Inaccessible
                }
            },
            false,
        )
        .unwrap();
        assert_eq!(scan.browser, Some(ChromiumBrowser::Edge), "keeps going");

        let aborted = detect_extension_installation(
            &paths,
            |_| ProbeResult::Failed("EIO: i/o error".into()),
            |_| ProbeResult::Inaccessible,
            false,
        );
        assert_eq!(
            aborted.unwrap_err(),
            "EIO: i/o error",
            "throw, not continue"
        );
    }

    #[test]
    fn empty_path_list_is_not_installed_without_calling_the_probes() {
        let mut called = false;
        let scan = detect_extension_installation(
            &[],
            |_| {
                called = true;
                ProbeResult::Found(vec!["Default".into()])
            },
            |_| ProbeResult::Found(()),
            true,
        )
        .unwrap();
        assert!(!scan.is_installed);
        assert_eq!(scan.browser, None);
        assert!(!called);
    }

    #[test]
    fn ant_ids_are_tried_inside_one_profile_before_the_next() {
        // Extension present only as the DEV id in the SECOND profile.
        let paths = vec![(ChromiumBrowser::Chrome, PathBuf::from("/c"))];
        let mut checked: Vec<String> = Vec::new();
        let scan = detect_extension_installation(
            &paths,
            |_| ProbeResult::Found(vec!["Default".into(), "Profile 1".into()]),
            |p| {
                let path = p.to_string_lossy().replace('\\', "/");
                checked.push(path.clone());
                if path.ends_with(&format!("/c/Profile 1/Extensions/{DEV_EXTENSION_ID}")) {
                    ProbeResult::Found(())
                } else {
                    ProbeResult::Inaccessible
                }
            },
            true,
        )
        .unwrap();
        assert!(scan.is_installed);
        assert_eq!(
            checked,
            vec![
                "/c/Default/Extensions/fcoeoabgfenejglbffodgkkbkcdhcgfn",
                "/c/Default/Extensions/dihbgbndebgnbjfmelmegjepbnkhlgni",
                "/c/Default/Extensions/dngcpimnedloihjnnfngkgjoidhnaolf",
                "/c/Profile 1/Extensions/fcoeoabgfenejglbffodgkkbkcdhcgfn",
                "/c/Profile 1/Extensions/dihbgbndebgnbjfmelmegjepbnkhlgni",
            ]
        );
    }

    #[test]
    fn profile_order_is_readdir_order_not_sorted() {
        // Legacy maps readdir entries straight to profileDirs, so "Profile 2"
        // before "Default" is probed first. Pinning this keeps a future
        // tidy-up from changing WHICH profile reports the install.
        let paths = vec![(ChromiumBrowser::Chrome, PathBuf::from("/c"))];
        let mut order: Vec<String> = Vec::new();
        detect_extension_installation(
            &paths,
            |_| ProbeResult::Found(vec!["Profile 2".into(), "Default".into()]),
            |p| {
                order.push(p.to_string_lossy().replace('\\', "/"));
                ProbeResult::Inaccessible
            },
            false,
        )
        .unwrap();
        assert!(order[0].contains("Profile 2"), "got {order:?}");
        assert!(order[1].contains("Default"));
    }

    #[test]
    fn tab_tracking_clears_at_the_cap_only_for_a_new_id() {
        let mut tabs = TrackedTabs::new();
        for id in 0..MAX_TRACKED_TABS as i64 {
            tabs.track(id);
        }
        assert_eq!(tabs.len(), MAX_TRACKED_TABS);
        // Re-adding an existing id at the cap does NOT wipe the set.
        tabs.track(0);
        assert_eq!(tabs.len(), MAX_TRACKED_TABS);
        assert!(tabs.is_tracked(7));
        // A genuinely new id at the cap clears everything, then holds just it.
        tabs.track(9999);
        assert_eq!(tabs.len(), 1);
        assert!(tabs.is_tracked(9999));
        assert!(!tabs.is_tracked(0));
        assert!(!TrackedTabs::new().is_tracked(1));
    }

    #[test]
    fn socket_paths_carry_only_the_windows_pipe_name() {
        assert_eq!(
            secure_socket_path(ChromePlatform::Windows, "alice", 4242),
            "\\\\.\\pipe\\claude-mcp-browser-bridge-alice"
        );
    }

    #[test]
    fn windows_reports_one_pipe() {
        assert_eq!(
            all_socket_paths(
                ChromePlatform::Windows,
                "alice",
                Path::new("/var/tmp"),
                Some(vec!["x.sock".into()])
            ),
            vec!["\\\\.\\pipe\\claude-mcp-browser-bridge-alice".to_string()]
        );
    }

    #[test]
    fn launch_commands_are_windows_rundll32() {
        let win = open_in_chrome_command(
            ChromePlatform::Windows,
            ChromiumBrowser::Edge,
            "https://x?a&b",
        );
        assert_eq!(
            win,
            vec![LaunchCommand {
                program: "rundll32".into(),
                // NOT `cmd /C start`: the URL's & and | must not reach a shell.
                args: vec!["url,OpenURL".into(), "https://x?a&b".into()]
            }]
        );
    }

    #[test]
    fn open_in_chrome_uses_the_only_windows_candidate() {
        let mut tried = Vec::new();
        let ok = open_in_chrome(
            ChromePlatform::Windows,
            Some(ChromiumBrowser::Chrome),
            "https://x",
            |command| {
                tried.push(command.program.clone());
                0
            },
        );
        assert!(ok);
        assert_eq!(tried, vec!["rundll32"]);

        // No browser at all: nothing is spawned.
        let mut spawned = false;
        assert!(!open_in_chrome(ChromePlatform::Windows, None, "u", |_| {
            spawned = true;
            0
        }));
        assert!(!spawned);
    }

    #[test]
    fn nothing_launches_a_browser_from_a_test() {
        // The guard for migration-loop rule 6: every path in this module goes
        // through the injected `spawn`, and the real process spawn lives in the
        // CLI entrypoint, so reaching it from here would be a regression.
        let mut called = 0;
        open_in_chrome(
            ChromePlatform::Windows,
            Some(ChromiumBrowser::Chrome),
            "https://x",
            |_| {
                called += 1;
                0
            },
        );
        assert_eq!(called, 1, "the seam is the only exit");
    }

    #[test]
    fn allowed_origins_always_include_prod_with_the_trailing_slash() {
        assert_eq!(
            allowed_origins(false),
            vec![format!("chrome-extension://{PROD_EXTENSION_ID}/")]
        );
        let ant = allowed_origins(true);
        assert_eq!(ant.len(), 3);
        assert_eq!(ant[0], format!("chrome-extension://{PROD_EXTENSION_ID}/"));
        assert_eq!(ant[1], format!("chrome-extension://{DEV_EXTENSION_ID}/"));
        assert_eq!(ant[2], format!("chrome-extension://{ANT_EXTENSION_ID}/"));
        for origin in &ant {
            assert!(origin.ends_with('/'), "Chrome requires the trailing slash");
            assert!(origin.starts_with("chrome-extension://"));
        }
    }

    #[test]
    fn platform_helper_is_windows_only() {
        // The `uses_unix_sockets()` assertion is gone with the method: it was a
        // constant `false` and its only two consumers were the deleted unix
        // arms in `start`/`stop` (round 120).
        assert_eq!(ChromePlatform::Windows.as_str(), "windows");
        assert_eq!(ChromePlatform::current(), ChromePlatform::Windows);
    }

    #[test]
    fn real_filesystem_probes_do_not_error_on_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        assert!(matches!(
            list_directory_entries(&missing),
            ProbeResult::Inaccessible
        ));
        assert!(matches!(
            list_extension_dir(&missing),
            ProbeResult::Inaccessible
        ));
        // A FILE where a directory is expected is also "not installed", not a
        // crash: readdir on a file is ENOTDIR/EISDIR-class.
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(matches!(
            list_directory_entries(&file),
            ProbeResult::Inaccessible
        ));
        // A real directory listing works and filters non-directories out.
        std::fs::create_dir(dir.path().join("Default")).unwrap();
        let ProbeResult::Found(names) = list_directory_entries(dir.path()) else {
            panic!("expected a listing");
        };
        assert_eq!(
            names,
            vec!["Default".to_string()],
            "the plain file is skipped"
        );
    }

    #[test]
    fn end_to_end_scan_against_a_real_tempdir_profile_tree() {
        let dir = tempfile::tempdir().unwrap();
        let chrome = dir.path().join("chrome");
        let ext = chrome
            .join("Profile 1")
            .join("Extensions")
            .join(PROD_EXTENSION_ID);
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::create_dir_all(chrome.join("Default").join("Extensions")).unwrap();
        let paths = vec![(ChromiumBrowser::Chrome, chrome)];
        let scan = detect_extension_installation(
            &paths,
            list_directory_entries,
            list_extension_dir,
            false,
        )
        .unwrap();
        assert!(scan.is_installed, "extension in Profile 1 is found");
        assert_eq!(scan.browser, Some(ChromiumBrowser::Chrome));
        // Same tree, browser root absent -> not installed, no error.
        let scan = detect_extension_installation(
            &[(ChromiumBrowser::Brave, dir.path().join("brave"))],
            list_directory_entries,
            list_extension_dir,
            false,
        )
        .unwrap();
        assert!(!scan.is_installed);
    }

    // -----------------------------------------------------------------------
    // JS value layer: byte-for-byte against live V8
    // -----------------------------------------------------------------------
    //
    // This table is generated, not typed. Producer chain (all in
    // `.tmp-vim-probe/chrome-diff/`): `extract_patch_files.ps1` pulls the
    // clone's oracle `cases.jsonl` out of patch 0016, `golden.mjs` runs each
    // case through REAL bun (`JSON.stringify(JSON.parse(t))`,
    // `JSON.stringify(..., null, 2)`, `String(n)`), `gen_golden_all.mjs` merges
    // those 112 rows with 61 more that pin rules the clone's oracle does not
    // cover (integer-key hoisting, lone-surrogate re-emit, the ±1e400 `null`
    // rule, above-2^53 integer rounding, subnormals, the 1e21/1e-7 thresholds),
    // verifying every added expectation against live V8 before writing it, and
    // `gen_rust_rows.mjs` renders the rows below as ASCII-only Rust literals.
    //
    // So each `Some(..)` is V8's own bytes. A failure here is a divergence from
    // `JSON.stringify`, never a disagreement about what `JSON.stringify` does.

    /// `(op, input, expected)`; `None` expected means real `JSON.parse` threw.
    const JS_GOLDEN: &[(&str, &str, Option<&str>)] = &[
        ("number", "0", Some("0")),
        ("number", "0", Some("0")),
        ("number", "1", Some("1")),
        ("number", "-3", Some("-3")),
        ("number", "100", Some("100")),
        ("number", "0.1", Some("0.1")),
        ("number", "0.5", Some("0.5")),
        ("number", "0.25", Some("0.25")),
        ("number", "0.75", Some("0.75")),
        ("number", "1234.5", Some("1234.5")),
        ("number", "-1234.5", Some("-1234.5")),
        ("number", "1.005", Some("1.005")),
        ("number", "0.000001", Some("0.000001")),
        ("number", "1e-7", Some("1e-7")),
        ("number", "1.5e-7", Some("1.5e-7")),
        ("number", "2.5e-9", Some("2.5e-9")),
        (
            "number",
            "100000000000000000000",
            Some("100000000000000000000"),
        ),
        ("number", "1e+21", Some("1e+21")),
        ("number", "1e+22", Some("1e+22")),
        ("number", "123456789.123", Some("123456789.123")),
        (
            "number",
            "123456789012345680000",
            Some("123456789012345680000"),
        ),
        ("number", "5e-324", Some("5e-324")),
        (
            "number",
            "2.2250738585072014e-308",
            Some("2.2250738585072014e-308"),
        ),
        (
            "number",
            "1.7976931348623157e+308",
            Some("1.7976931348623157e+308"),
        ),
        ("number", "9007199254740992", Some("9007199254740992")),
        ("number", "9007199254740992", Some("9007199254740992")),
        ("number", "1000000000000000100", Some("1000000000000000100")),
        ("number", "4503599627370496", Some("4503599627370496")),
        ("number", "0.30000000000000004", Some("0.30000000000000004")),
        ("number", "1.1", Some("1.1")),
        ("number", "2.2", Some("2.2")),
        ("number", "3.3", Some("3.3")),
        ("number", "0.00001", Some("0.00001")),
        ("number", "1000000000000000", Some("1000000000000000")),
        ("number", "10000000000000000", Some("10000000000000000")),
        ("number", "1024", Some("1024")),
        ("number", "255", Some("255")),
        ("number", "256", Some("256")),
        ("number", "-0.5", Some("-0.5")),
        ("number", "6.02e+23", Some("6.02e+23")),
        ("number", "1.2345678901234567", Some("1.2345678901234567")),
        (
            "number",
            "999999999999999900000",
            Some("999999999999999900000"),
        ),
        ("number", "1e-323", Some("1e-323")),
        ("number", "7.5e+300", Some("7.5e+300")),
        ("number", "5e-324", Some("5e-324")),
        ("number", "5e-324", Some("5e-324")),
        (
            "roundtrip",
            "{\"a\":1,\"b\":[true,null,\"x\"],\"c\":{\"d\":1.5}}",
            Some("{\"a\":1,\"b\":[true,null,\"x\"],\"c\":{\"d\":1.5}}"),
        ),
        ("roundtrip", "{\"b\":1,\"a\":2}", Some("{\"b\":1,\"a\":2}")),
        ("roundtrip", "{\"a\":1,\"a\":2}", Some("{\"a\":2}")),
        (
            "roundtrip",
            "{\"a\":1,\"b\":2,\"a\":3}",
            Some("{\"a\":3,\"b\":2}"),
        ),
        ("roundtrip", "\"\\u0000\"", Some("\"\\u0000\"")),
        (
            "roundtrip",
            "\"a\\\"b\\\\c\\u0007\\u001f\\nd\"",
            Some("\"a\\\"b\\\\c\\u0007\\u001f\\nd\""),
        ),
        (
            "roundtrip",
            "\"h\u{e9}llo \u{65e5}\u{672c}\u{8a9e} \u{2028}\u{2029}\u{7f}\"",
            Some("\"h\u{e9}llo \u{65e5}\u{672c}\u{8a9e} \u{2028}\u{2029}\u{7f}\""),
        ),
        ("roundtrip", "\"\u{1f600}\"", Some("\"\u{1f600}\"")),
        ("roundtrip", "\"\u{1f600}x\"", Some("\"\u{1f600}x\"")),
        ("roundtrip", "1e2", Some("100")),
        ("roundtrip", "1E+2", Some("100")),
        ("roundtrip", "-0", Some("0")),
        ("roundtrip", "1.0", Some("1")),
        ("roundtrip", "0.1", Some("0.1")),
        ("roundtrip", "1e21", Some("1e+21")),
        ("roundtrip", "1e-7", Some("1e-7")),
        ("roundtrip", "1e400", Some("null")),
        ("roundtrip", "1e-400", Some("0")),
        (
            "roundtrip",
            "123456789012345678901234567890",
            Some("1.2345678901234568e+29"),
        ),
        (
            "roundtrip",
            "0.30000000000000004",
            Some("0.30000000000000004"),
        ),
        ("roundtrip", "  \t\r\n[1, 2] ", Some("[1,2]")),
        (
            "roundtrip",
            "{\"nested\":{\"deep\":{\"deeper\":[1,[2,[3]]]}}}",
            Some("{\"nested\":{\"deep\":{\"deeper\":[1,[2,[3]]]}}}"),
        ),
        ("roundtrip", "[1,2,3]", Some("[1,2,3]")),
        ("roundtrip", "\"\"", Some("\"\"")),
        ("roundtrip", "{}", Some("{}")),
        ("roundtrip", "[]", Some("[]")),
        ("roundtrip", "true", Some("true")),
        ("roundtrip", "false", Some("false")),
        ("roundtrip", "null", Some("null")),
        ("roundtrip", "", None),
        ("roundtrip", "1 2", None),
        ("roundtrip", "{", None),
        ("roundtrip", "[1,]", None),
        ("roundtrip", "{\"a\":1,}", None),
        ("roundtrip", "01", None),
        ("roundtrip", "nul", None),
        ("roundtrip", "'a'", None),
        ("roundtrip", "\"a", None),
        ("roundtrip", "{\"a\" 1}", None),
        ("roundtrip", "tru", None),
        ("roundtrip", ".5", None),
        ("roundtrip", "5.", None),
        ("roundtrip", "+5", None),
        ("roundtrip", "1e", None),
        ("roundtrip", "1e+", None),
        ("roundtrip", "--1", None),
        ("roundtrip", "[1 2]", None),
        ("roundtrip", "\u{b}1", None),
        ("roundtrip", "NaN", None),
        ("roundtrip", "Infinity", None),
        ("roundtrip", "{\"a\":}", None),
        ("roundtrip", "[,]", None),
        ("roundtrip", "{\"a\"", None),
        ("roundtrip", "[", None),
        ("roundtrip", "\"\\x41\"", None),
        ("roundtrip", "\"\\u12\"", None),
        ("roundtrip", "\"\\ud800\"", Some("\"\\ud800\"")),
        (
            "pretty",
            "{\"b\":1,\"a\":[1,{\"c\":true}],\"e\":[],\"o\":{}}",
            Some(
                "{\n  \"b\": 1,\n  \"a\": [\n    1,\n    {\n      \"c\": true\n    }\n  ],\n  \"e\": [],\n  \"o\": {}\n}",
            ),
        ),
        ("pretty", "[[]]", Some("[\n  []\n]")),
        ("pretty", "{}", Some("{}")),
        ("pretty", "[]", Some("[]")),
        (
            "pretty",
            "[[1,2],[3]]",
            Some("[\n  [\n    1,\n    2\n  ],\n  [\n    3\n  ]\n]"),
        ),
        ("pretty", "null", Some("null")),
        ("pretty", "\"x\"", Some("\"x\"")),
        ("pretty", "5", Some("5")),
        ("pretty", "{\"only\":1}", Some("{\n  \"only\": 1\n}")),
        (
            "roundtrip",
            "{\"b\":1,\"2\":2,\"a\":3,\"2\":4}",
            Some("{\"2\":4,\"b\":1,\"a\":3}"),
        ),
        (
            "roundtrip",
            "{\"10\":1,\"9\":2,\"2\":3}",
            Some("{\"2\":3,\"9\":2,\"10\":1}"),
        ),
        (
            "roundtrip",
            "{\"a\":0,\"4294967294\":1}",
            Some("{\"4294967294\":1,\"a\":0}"),
        ),
        (
            "roundtrip",
            "{\"a\":0,\"4294967295\":1}",
            Some("{\"a\":0,\"4294967295\":1}"),
        ),
        (
            "roundtrip",
            "{\"a\":0,\"01\":1}",
            Some("{\"a\":0,\"01\":1}"),
        ),
        ("roundtrip", "{\"a\":0,\"0\":1}", Some("{\"0\":1,\"a\":0}")),
        (
            "roundtrip",
            "{\"a\":0,\"4294967296\":1}",
            Some("{\"a\":0,\"4294967296\":1}"),
        ),
        (
            "roundtrip",
            "{\"a\":0,\"9007199254740991\":1}",
            Some("{\"a\":0,\"9007199254740991\":1}"),
        ),
        (
            "roundtrip",
            "{\"x\":{\"5\":1,\"b\":2,\"2\":3}}",
            Some("{\"x\":{\"2\":3,\"5\":1,\"b\":2}}"),
        ),
        (
            "roundtrip",
            "\"a\\ud800b\\udc00c\"",
            Some("\"a\\ud800b\\udc00c\""),
        ),
        ("roundtrip", "\"\\udfff\"", Some("\"\\udfff\"")),
        ("roundtrip", "\"\\udead\"", Some("\"\\udead\"")),
        ("roundtrip", "\"\\ud800x\"", Some("\"\\ud800x\"")),
        (
            "roundtrip",
            "\"\\u00e9\\u65e5\"",
            Some("\"\u{e9}\u{65e5}\""),
        ),
        (
            "roundtrip",
            "\"a\\u0001b\\u001fc\"",
            Some("\"a\\u0001b\\u001fc\""),
        ),
        (
            "roundtrip",
            "{\"x\":1e400,\"y\":-1e400,\"z\":1e-400}",
            Some("{\"x\":null,\"y\":null,\"z\":0}"),
        ),
        ("roundtrip", "[1e400,-1e400,1e-400]", Some("[null,null,0]")),
        ("roundtrip", "1e400", Some("null")),
        ("roundtrip", "-1e400", Some("null")),
        (
            "roundtrip",
            "\"\\u007f\\u0085\\u00a0\\u2028\\u2029\\ufeff\"",
            Some("\"\u{7f}\u{85}\u{a0}\u{2028}\u{2029}\u{feff}\""),
        ),
        (
            "roundtrip",
            "\"\\u00e9\\ud83d\\ude00\"",
            Some("\"\u{e9}\u{1f600}\""),
        ),
        (
            "roundtrip",
            "  \t\r\n{\"a\" : 1 , \"b\":[ ] } \n",
            Some("{\"a\":1,\"b\":[]}"),
        ),
        (
            "roundtrip",
            "{\"a\":{\"b\":{\"c\":{\"d\":[[[1]]]}}}}",
            Some("{\"a\":{\"b\":{\"c\":{\"d\":[[[1]]]}}}}"),
        ),
        ("roundtrip", "{\"\\ud800\":1}", Some("{\"\\ud800\":1}")),
        ("roundtrip", "1e21", Some("1e+21")),
        ("roundtrip", "-1e21", Some("-1e+21")),
        ("roundtrip", "1000000000000000000000.0", Some("1e+21")),
        ("roundtrip", "[[-0]]", Some("[[0]]")),
        (
            "roundtrip",
            "{\"b\":1,\"a\":1,\"b\":2}",
            Some("{\"b\":2,\"a\":1}"),
        ),
        (
            "roundtrip",
            "{\"z\":9007199254740993}",
            Some("{\"z\":9007199254740992}"),
        ),
        (
            "roundtrip",
            "{\"z\":9007199254740993.5}",
            Some("{\"z\":9007199254740994}"),
        ),
        (
            "roundtrip",
            "{\"a\":1,\"b\":{\"c\":[{\"d\":[1,[2,3]]}]}}",
            Some("{\"a\":1,\"b\":{\"c\":[{\"d\":[1,[2,3]]}]}}"),
        ),
        (
            "pretty",
            "{\"a\":{\"b\":[1,{\"c\":2}]}}",
            Some(
                "{\n  \"a\": {\n    \"b\": [\n      1,\n      {\n        \"c\": 2\n      }\n    ]\n  }\n}",
            ),
        ),
        (
            "pretty",
            "{\"\":{\"\":[]}}",
            Some("{\n  \"\": {\n    \"\": []\n  }\n}"),
        ),
        (
            "pretty",
            "{\"1\":1,\"2\":2,\"b\":3,\"a\":4}",
            Some("{\n  \"1\": 1,\n  \"2\": 2,\n  \"b\": 3,\n  \"a\": 4\n}"),
        ),
        ("pretty", "[[]]", Some("[\n  []\n]")),
        ("number", "1e21", Some("1e+21")),
        ("number", "1e20", Some("100000000000000000000")),
        ("number", "1e-6", Some("0.000001")),
        ("number", "1e-7", Some("1e-7")),
        (
            "number",
            "9.999999999999998e21",
            Some("9.999999999999998e+21"),
        ),
        (
            "number",
            "12345678901234567000",
            Some("12345678901234567000"),
        ),
        ("number", "0.3333333333333333", Some("0.3333333333333333")),
        ("number", "9007199254740992", Some("9007199254740992")),
        ("number", "1e308", Some("1e+308")),
        ("number", "-0", Some("0")),
        ("number", "1e-310", Some("1e-310")),
        (
            "number",
            "2.2250738585072009e-308",
            Some("2.225073858507201e-308"),
        ),
        ("number", "1.1e-320", Some("1.1e-320")),
        ("number", "1e17", Some("100000000000000000")),
        ("number", "1e18", Some("1000000000000000000")),
        ("number", "1e19", Some("10000000000000000000")),
        ("number", "1.5e-8", Some("1.5e-8")),
        ("number", "1234567890.123456", Some("1234567890.123456")),
        ("number", "4294967295", Some("4294967295")),
        ("number", "9007199254740994", Some("9007199254740994")),
        ("number", "999999999999999", Some("999999999999999")),
        ("number", "0.000000015625", Some("1.5625e-8")),
        ("number", "1e-323", Some("1e-323")),
        (
            "number",
            "1.7976931348623157e308",
            Some("1.7976931348623157e+308"),
        ),
        ("number", "1234567890123456789", Some("1234567890123456800")),
    ];

    /// One golden row -> the string this layer produces for its op.
    fn js_golden_run(op: &str, input: &str) -> String {
        match op {
            "number" => match input.parse::<f64>() {
                Ok(x) => js_number_to_string(x),
                Err(_) => "<err>".to_string(),
            },
            "roundtrip" => match js_parse(input) {
                Ok(v) => js_stringify(&v),
                Err(_) => "<err>".to_string(),
            },
            "pretty" => match js_parse(input) {
                Ok(v) => js_stringify_pretty(&v, 2),
                Err(_) => "<err>".to_string(),
            },
            other => panic!("unknown golden op {other}"),
        }
    }

    #[test]
    fn js_value_layer_matches_v8_byte_for_byte() {
        let mut seen = std::collections::BTreeMap::new();
        for (op, input, want) in JS_GOLDEN {
            let got = js_golden_run(op, input);
            assert_eq!(got, want.unwrap_or("<err>"), "golden {op} case {input:?}");
            *seen.entry(*op).or_insert(0usize) += 1;
        }
        // Fail loudly if the table is ever trimmed, so a passing run cannot mean
        // "fewer cases checked" without a diff.
        assert_eq!(seen.get("number"), Some(&71));
        assert_eq!(seen.get("roundtrip"), Some(&89));
        assert_eq!(seen.get("pretty"), Some(&13));
        assert_eq!(JS_GOLDEN.len(), 173);
    }

    #[test]
    fn serde_json_is_the_reason_this_layer_exists() {
        // The divergence classes measured in
        // docs/rust-rewrite/CHROME_MERGE_DECISION.md, side by side: what legacy
        // emits (this layer, verified against V8 above) vs what
        // `serde_json::Value` emits. `serde_json` now enables `preserve_order`,
        // which closed the key-order class; this test keeps the remaining
        // classes visible so the `JsValue` layer is not removed as "redundant".
        let key_order = "{\"b\":1,\"a\":2}";
        let ours = js_stringify(&js_parse(key_order).unwrap());
        assert_eq!(ours, key_order, "js layer on {key_order}");
        let serde_says = serde_json::from_str::<serde_json::Value>(key_order)
            .map(|v| serde_json::to_string(&v).unwrap());
        assert_eq!(
            serde_says.as_deref().ok(),
            Some(key_order),
            "preserve_order makes serde_json keep insertion order"
        );

        for (input, legacy) in [
            ("{\"x\":-0}", "{\"x\":0}"),
            // `1e400` is a parse error for serde, not merely a different shape:
            // a Chrome-sent tool_response we would drop instead of forward.
            ("{\"x\":1e400}", "{\"x\":null}"),
            // The fourth class is not a formatting difference: `JSON.parse`
            // rounds an above-2^53 integer to the nearest double, so legacy
            // forwards 9007199254740992 while serde forwards the literal it
            // kept as a big integer. Same parse, different value on the wire.
            ("{\"z\":9007199254740993}", "{\"z\":9007199254740992}"),
        ] {
            let ours = js_stringify(&js_parse(input).unwrap());
            assert_eq!(ours, legacy, "js layer on {input}");
            let serde_says = serde_json::from_str::<serde_json::Value>(input)
                .map(|v| serde_json::to_string(&v).unwrap());
            assert_ne!(
                serde_says.as_deref().ok(),
                Some(legacy),
                "serde_json was supposed to differ on {input}, but it matched: {serde_says:?}"
            );
        }
        assert!(serde_json::from_str::<serde_json::Value>("{\"x\":1e400}").is_err());
        assert!(js_parse("{\"x\":1e400}").is_ok());
    }

    #[test]
    fn lone_surrogates_survive_the_round_trip_the_way_v8_re_emits_them() {
        // The clone's layer substituted U+FFFD here; that changes the bytes.
        let value = js_parse("\"a\\ud800b\\udc00c\"").unwrap();
        let units = value.as_units().unwrap();
        assert_eq!(units, &[0x61, 0xd800, 0x62, 0xdc00, 0x63]);
        assert_eq!(js_stringify(&value), "\"a\\ud800b\\udc00c\"");
        // Lossy UTF-8 is available but is explicitly not the wire form.
        assert_eq!(value.as_str().unwrap(), "a\u{fffd}b\u{fffd}c");
        // A well-formed pair is a character, not an escape.
        assert_eq!(
            js_stringify(&js_parse("\"\\ud83d\\ude00\"").unwrap()),
            "\"\u{1f600}\""
        );
    }

    #[test]
    fn integer_like_keys_are_hoisted_ahead_of_insertion_order() {
        // The clone's layer kept pure insertion order, which is wrong for
        // foreign data: JS numbers object keys first, ascending, up to
        // 2^32-2 (so 4294967295 and `01` are ordinary string keys).
        let value = js_parse("{\"b\":1,\"2\":2,\"a\":3,\"2\":4}").unwrap();
        let keys: Vec<String> = value
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, _)| String::from_utf16_lossy(k))
            .collect();
        assert_eq!(keys, vec!["2", "b", "a"]);
        assert_eq!(js_stringify(&value), "{\"2\":4,\"b\":1,\"a\":3}");
        let units = |s: &str| s.chars().map(|c| c as u16).collect::<Vec<u16>>();
        assert!(
            array_index(&units("4294967294")).is_some(),
            "IntegerIndexMax is inclusive"
        );
        assert!(array_index(&units("4294967295")).is_none());
        assert!(array_index(&units("01")).is_none());
        assert!(array_index(&units("0")).is_some());
        assert!(array_index(&units("")).is_none());
    }

    #[test]
    fn number_to_string_matches_the_ecmascript_thresholds() {
        // §22.1.1.2.1: integer form below 1e21, plain decimal above 1e-7,
        // exponential otherwise, and `-0` is `"0"` (never Rust's `-0.0`).
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1e20), "100000000000000000000");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(1e-6), "0.000001");
        assert_eq!(js_number_to_string(1e-7), "1e-7");
        assert_eq!(js_number_to_string(f64::INFINITY), "Infinity");
        assert_eq!(js_number_to_string(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
        // The serializer is what turns non-finite into `null`, per JSON.
        assert_eq!(js_stringify(&JsValue::Number(f64::INFINITY)), "null");
        assert_eq!(js_stringify(&JsValue::Number(0.0 / 0.0)), "null");
        assert_eq!(js_stringify(&JsValue::string("a")).len(), 3);
    }

    #[test]
    fn value_helpers_mirror_js_property_access() {
        let value = js_parse("{\"type\":\"tool_response\",\"ok\":true,\"n\":5}").unwrap();
        assert_eq!(
            value.get("type").and_then(|v| v.as_str()).as_deref(),
            Some("tool_response")
        );
        assert_eq!(value.get("n").and_then(JsValue::as_number), Some(5.0));
        assert!(
            value.get("missing").is_none(),
            "missing key is undefined, not null"
        );
        assert!(JsValue::Null.get("any").is_none(), "non-object receiver");
        assert_eq!(value.as_array(), None);
        assert_eq!(
            js_stringify(&js_parse("[1,[2,[3]]]").unwrap()),
            "[1,[2,[3]]]"
        );
        // `js_escape_str` exists for the six hand-built literal sites
        // (`{"type":"status_response",...}`), where the keys are ours and only
        // the interleaved values are foreign. Same quoting rules as the value
        // path, so it must agree with `js_stringify` on a `JsValue::Str`.
        let mut framed = String::new();
        js_escape_str("status_response", &mut framed);
        assert_eq!(framed, "\"status_response\"");
        let mut odd = String::new();
        js_escape_str("a\"\t\u{7f}\u{1f600}", &mut odd);
        assert_eq!(odd, js_stringify(&JsValue::string("a\"\t\u{7f}\u{1f600}")));
        // A parse error carries a position; the message text is ours, not V8's.
        let err = js_parse("{\"a\":}").unwrap_err();
        assert!(err.pos > 0);
        assert!(!err.msg.is_empty());
    }

    #[test]
    fn json_parser_rejects_hostile_nesting() {
        let shallow = format!("{}0{}", "[".repeat(32), "]".repeat(32));
        assert!(js_parse(&shallow).is_ok());

        let hostile = format!(
            "{}0{}",
            "[".repeat(JS_MAX_NESTING_DEPTH + 1),
            "]".repeat(JS_MAX_NESTING_DEPTH + 1)
        );
        let err = js_parse(&hostile).unwrap_err();
        assert_eq!(err.msg, "JSON nesting exceeds the maximum depth");
    }

    // -----------------------------------------------------------------------
    // ChromeMessageReader
    // -----------------------------------------------------------------------
    //
    // Every expectation below is the printed output of
    // `.tmp-vim-probe/chromeq2/reader_oracle.mjs`, which extracts the REAL
    // `class ChromeMessageReader {` block out of
    // `src/utils/claudeInChrome/chromeNativeHost.ts`, runs it under bun against
    // a fake `process.stdin` emitter, and awaits each `read()` on a real 15 ms
    // timer so "WAITING" means the promise genuinely stayed pending. Scenario
    // letters (A-I) are that script's case names; `chromeq2/ORACLE.md` has the
    // same nine in prose.

    /// `[header, body]` as the bytes a real stdin chunk would carry.
    fn frame_bytes(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn reader_clean_eof_is_a_disconnect_not_an_error() {
        // A: `eof()` with an empty buffer -> `VAL=null`, no logs.
        let mut reader = ChromeMessageReader::new();
        assert_eq!(reader.read(), ChromeRead::NeedData, "empty buffer parks");
        reader.close();
        assert_eq!(reader.read(), ChromeRead::Disconnect);
        // I: `closed` is sticky — a second read does not fall through to the
        // buffer.
        assert_eq!(reader.read(), ChromeRead::Disconnect);
        assert!(reader.is_closed());
    }

    #[test]
    fn reader_drops_a_complete_frame_that_arrives_after_eof() {
        // The consequence of the sticky flag, and the one ordering difference
        // a pump could get wrong: legacy's `read()` checks `closed` at `:502`
        // BEFORE looking at the buffer, so bytes that were never consumed
        // before `end` are never delivered. Push a whole frame, then `end`,
        // then read -> `null`, NOT the frame.
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&frame_bytes(b"x"));
        reader.close();
        assert_eq!(reader.read(), ChromeRead::Disconnect);
        assert_eq!(reader.buffered(), b"\x01\x00\x00\x00x", "buffer untouched");
    }

    #[test]
    fn reader_delivers_frame_then_disconnect_at_eof() {
        // B: push `0100000078`, read -> `"x"`, then `end`, read -> `null`.
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&frame_bytes(b"x"));
        assert_eq!(reader.read(), ChromeRead::Frame(b"x".to_vec()));
        assert!(reader.buffered().is_empty(), "the frame was consumed");
        reader.close();
        assert_eq!(reader.read(), ChromeRead::Disconnect);
    }

    #[test]
    fn reader_rejects_zero_and_oversized_length_without_consuming() {
        // C and D: the oracle's `000000000909` (declared 0, plus trailing junk)
        // and `0000100178` (declared 17825792, plus one body byte). Neither is
        // an error and NEITHER sends a frame to Chrome — contrast with every
        // malformed-body path, which answers `{"type":"error",...}`.
        for (declared, extra) in [(0u32, vec![9u8, 9]), (17_825_792u32, vec![b'x'])] {
            let mut bytes = declared.to_le_bytes().to_vec();
            bytes.extend_from_slice(&extra);
            let mut reader = ChromeMessageReader::new();
            reader.push_chunk(&bytes);
            assert_eq!(
                reader.read(),
                ChromeRead::InvalidLength(declared),
                "len {declared}"
            );
            // `:480-485` returns before the `subarray`, so the header is still
            // there — and a second read reports the same length again, which is
            // exactly why the oracle logs it twice for one chunk.
            assert_eq!(reader.buffered(), bytes.as_slice());
            assert_eq!(reader.read(), ChromeRead::InvalidLength(declared));
            assert!(!reader.is_closed(), "legacy never sets closed here");
        }

        // A rejected length PERMANENTLY WEDGES the stream, measured in
        // `.tmp-vim-probe/chromedispatch/reader_extra.mjs` case J: after
        // `00000000` the reader returns null on EVERY later read, even once a
        // perfectly good frame has been appended behind the bad header, because
        // the header is never consumed and is always the first thing looked at.
        // Buffer goes 4 -> 9 and stays 9. This is why the pump must stop rather
        // than skip the bad frame and carry on: carrying on is not available.
        let mut wedged = ChromeMessageReader::new();
        wedged.push_chunk(&0u32.to_le_bytes());
        assert_eq!(wedged.read(), ChromeRead::InvalidLength(0));
        wedged.push_chunk(&frame_bytes(b"y"));
        assert_eq!(
            wedged.read(),
            ChromeRead::InvalidLength(0),
            "the good frame behind it is unreachable"
        );
        assert_eq!(
            wedged.buffered().len(),
            9,
            "4 bad + 5 good, nothing consumed"
        );
        // The oversized boundary is `>`, so exactly 1 MiB is legal, and one
        // over it is not. Separate readers, because a buffer holding a legal
        // 1 MiB header stays parked waiting for its body rather than rejecting.
        let mut legal = ChromeMessageReader::new();
        legal.push_chunk(&(CHROME_MAX_MESSAGE_SIZE as u32).to_le_bytes());
        assert_eq!(
            legal.read(),
            ChromeRead::NeedData,
            "1 MiB is inside the limit, so it is a partial body, not a reject"
        );
        let mut over = ChromeMessageReader::new();
        over.push_chunk(&((CHROME_MAX_MESSAGE_SIZE + 1) as u32).to_le_bytes());
        assert_eq!(over.read(), ChromeRead::InvalidLength(1_048_577));
    }

    #[test]
    fn reader_parks_on_partial_header_and_partial_body() {
        // E: 3 header bytes then EOF -> WAITING, then null.
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&[1, 0, 0]);
        assert_eq!(reader.read(), ChromeRead::NeedData);
        reader.push_chunk(&[0]);
        assert_eq!(
            reader.read(),
            ChromeRead::NeedData,
            "a completed header with no body is still parked"
        );
        reader.close();
        assert_eq!(reader.read(), ChromeRead::Disconnect);

        // F: header alone, then the body in a second chunk (len 7).
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&7u32.to_le_bytes());
        assert_eq!(reader.read(), ChromeRead::NeedData);
        reader.push_chunk(b"{\"a\":1}");
        assert_eq!(
            reader.read(),
            ChromeRead::Frame(b"{\"a\":1}".to_vec()),
            "the two chunks were stitched"
        );
    }

    #[test]
    fn reader_delivers_two_frames_from_one_chunk_one_per_read() {
        // G: `01000000780100000079` -> `"x"` then `"y"` on successive reads.
        // Legacy's `tryProcessMessage` has no loop, so a single `data` event
        // resolves AT MOST one read; the residue has to wait for the next
        // `read()`. A `while` here would deliver both from one read and leave
        // the pump unable to interleave dispatch with framing.
        let mut reader = ChromeMessageReader::new();
        let mut chunk = frame_bytes(b"x");
        chunk.extend_from_slice(&frame_bytes(b"y"));
        reader.push_chunk(&chunk);
        assert_eq!(reader.read(), ChromeRead::Frame(b"x".to_vec()));
        assert_eq!(reader.buffered(), b"\x01\x00\x00\x00y");
        assert_eq!(reader.read(), ChromeRead::Frame(b"y".to_vec()));
        assert!(reader.buffered().is_empty());
        assert_eq!(reader.read(), ChromeRead::NeedData);
    }

    #[test]
    fn reader_accepts_exactly_max_frame() {
        // H: header declares 1048576; nothing arrives until the full body
        // does. Built at the real 1 MiB size because the check is `>`, and a
        // `<` typo must not pass by testing 1 MiB-1.
        let big = vec![b'a'; CHROME_MAX_MESSAGE_SIZE];
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&(CHROME_MAX_MESSAGE_SIZE as u32).to_le_bytes());
        assert_eq!(reader.read(), ChromeRead::NeedData);
        reader.push_chunk(&big[..1024]);
        assert_eq!(reader.read(), ChromeRead::NeedData, "still incomplete");
        reader.push_chunk(&big[1024..]);
        assert_eq!(reader.read(), ChromeRead::Frame(big));
    }

    // -----------------------------------------------------------------------
    // handleMessage dispatch, against the recorded ChromeNativeHost oracle
    // -----------------------------------------------------------------------

    /// Records what the host WOULD send. Nothing here opens a socket, spawns a
    /// process, or touches a real stream — the sink is the only escape from
    /// `handle_chrome_message`, so a test can assert every byte.
    #[derive(Default)]
    struct RecSink {
        lines: Vec<String>,
        chrome_json: Vec<String>,
        client_frames: Vec<(u32, Vec<u8>)>,
    }

    impl ChromeHostSink for RecSink {
        fn to_chrome(&mut self, json: &str) {
            self.chrome_json.push(json.to_string());
            self.lines.push(format!("OUT {}", json));
        }
        fn to_mcp_client(&mut self, client: u32, frame: &[u8]) {
            self.client_frames.push((client, frame.to_vec()));
            self.lines
                .push(format!("SOCK{} {}", client, decode_frame(frame)));
        }
        fn log(&mut self, line: &str) {
            // The trait carries the message only; the real `log()` prefixes it
            // with `[Claude Chrome Native Host] ` before `console.error`, and
            // that prefix belongs to the wiring, not the protocol.
            self.lines.push(format!("LOG {line}"));
        }
    }

    /// Render a framed buffer as `len=<n> body=<body>` so a test asserts the
    /// 4-byte LE header and the body in one line.
    fn decode_frame(frame: &[u8]) -> String {
        assert!(frame.len() >= 4, "a frame is at least its own header");
        let declared = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(
            declared,
            frame.len() - 4,
            "header must declare exactly the body that follows"
        );
        format!(
            "len={declared} body={}",
            String::from_utf8_lossy(&frame[4..])
        )
    }

    #[test]
    fn ping_and_get_status_emit_their_exact_frames() {
        // Oracle rows 1/15/33 and 2. `now_ms` is a parameter, so unlike the
        // harness (whose `Date` stub did not reach the extracted class — its
        // pong rows print the real 2026 clock, e.g. `1791843616750`) these are
        // reproducible.
        let clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        let now = 1_700_000_000_123f64;
        assert_eq!(
            handle_chrome_message(&clients, b"{\"type\":\"ping\"}", now, &mut sink),
            ChromeDispatch::Handled
        );
        // The expected string is a literal, NOT `format!`ed from `now`, so the
        // clock parameter and its rendering are checked independently.
        assert_eq!(
            sink.chrome_json,
            vec!["{\"type\":\"pong\",\"timestamp\":1700000000123}".to_string()]
        );
        assert_eq!(sink.chrome_json[0].len(), 41, "oracle row 1 pins len=41");
        assert_eq!(
            sink.lines,
            vec![
                "LOG Handling Chrome message type: ping",
                "LOG Responding to ping",
                "OUT {\"type\":\"pong\",\"timestamp\":1700000000123}",
            ]
        );

        let mut sink = RecSink::default();
        assert_eq!(
            handle_chrome_message(&clients, b"{\"type\":\"get_status\"}", 0.0, &mut sink),
            ChromeDispatch::Handled
        );
        // Row 2: len 56. `native_host_version` is `VERSION` = "1.0.0".
        assert_eq!(sink.chrome_json.len(), 1);
        assert_eq!(sink.chrome_json[0].len(), 56);
        assert_eq!(
            sink.chrome_json[0],
            "{\"type\":\"status_response\",\"native_host_version\":\"1.0.0\"}"
        );
        assert_eq!(
            sink.lines[0],
            "LOG Handling Chrome message type: get_status"
        );

        // Row 15: `{"type":"ping","extra":[1,2]}` still answers with ONLY the
        // two-member pong. `.passthrough()` keeps `extra` on the parsed object,
        // but `ping`'s reply is a hand-built literal at `:279-283`, so the key
        // must NOT ride along. The two forward arms (`tool_response`,
        // `notification`) are the only places foreign keys belong on the wire;
        // echoing them back here would double the payload Chrome just sent.
        let mut extra_sink = RecSink::default();
        handle_chrome_message(
            &clients,
            b"{\"type\":\"ping\",\"extra\":[1,2]}",
            now,
            &mut extra_sink,
        );
        assert_eq!(
            extra_sink.chrome_json,
            vec!["{\"type\":\"pong\",\"timestamp\":1700000000123}".to_string()],
            "an unmodelled inbound key must not leak into a hand-built reply"
        );
    }

    #[test]
    fn every_rejected_shape_gets_the_one_error_frame_with_no_detail() {
        // Oracle rows 3-12. zod's message differs per shape
        // (`expected object, received null` / `array` / `string` / `number` /
        // `boolean`, or `expected string, received undefined`/`number`), but
        // `:259-269` throws `parsed.error.message` away and only logs it, so
        // the WIRE bytes are identical for all ten. A port that leaked the
        // detail would be a divergence Chrome never sees.
        for body in [
            "not json",
            "",
            "{\"a\":1,}",
            "null",
            "{}",
            "{\"type\":5}",
            "[1]",
            "\"x\"",
            "7",
            "true",
        ] {
            let clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            let outcome = handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut sink);
            assert_eq!(outcome, ChromeDispatch::Rejected, "body {body:?}");
            assert_eq!(
                sink.chrome_json,
                vec!["{\"type\":\"error\",\"error\":\"Invalid message format\"}".to_string()],
                "body {body:?}"
            );
            assert_eq!(sink.chrome_json[0].len(), 49, "row 3/11 pin len=49");
            assert_eq!(sink.lines.len(), 2, "exactly one log line, then the frame");
            assert!(
                sink.lines[0] == "LOG Invalid JSON from Chrome:"
                    || sink.lines[0] == "LOG Invalid message from Chrome:",
                "unexpected first log for {body:?}: {:?}",
                sink.lines[0]
            );
            assert!(sink.client_frames.is_empty());
        }
    }

    #[test]
    fn unknown_type_falls_through_naming_the_type_including_non_ascii() {
        // Rows 13 and 14. Row 14's type is a non-ASCII name; it is written
        // below as a `\u{e9}` escape so the test INPUT carries no invisible
        // bytes, and the byte-level claim is the `len=54` the oracle prints:
        // the error string carries a 2-byte UTF-8 encoding of U+00E9, so a port
        // that sized the length prefix from UTF-16 units would emit 53 and
        // desync every peer on the other end.
        let clients = ChromeMcpClients::new();
        for (body, want) in [
            (
                "{\"type\":\"wat\"}",
                "{\"type\":\"error\",\"error\":\"Unknown message type: wat\"}",
            ),
            (
                "{\"type\":\"p\u{e9}ng\"}",
                "{\"type\":\"error\",\"error\":\"Unknown message type: p\u{e9}ng\"}",
            ),
        ] {
            let mut sink = RecSink::default();
            assert_eq!(
                handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut sink),
                ChromeDispatch::UnknownType
            );
            assert_eq!(sink.chrome_json, vec![want.to_string()]);
        }
        let mut sink = RecSink::default();
        handle_chrome_message(
            &clients,
            "{\"type\":\"p\u{e9}ng\"}".as_bytes(),
            0.0,
            &mut sink,
        );
        // Row 14 is `len=54`: 54 UTF-8 BYTES for a 53-unit JS string. A port
        // that measured the error text in UTF-16 units would size the length
        // prefix as 53 and desync every reader on the other end.
        assert_eq!(
            sink.chrome_json[0].encode_utf16().count(),
            53,
            "UTF-16 units"
        );
        assert_eq!(
            sink.chrome_json[0].as_bytes().len(),
            54,
            "UTF-8 bytes, which is what the 4-byte prefix declares"
        );
    }

    #[test]
    fn forwarded_tool_response_and_notification_keep_member_order() {
        // Rows 16-18 and the `chromeq2` D-cases. `{"b":1,"a":2}` forwards as
        // `{"b":1,"a":2}` (len 13) — `serde_json`'s BTreeMap would emit
        // `{"a":2,"b":1}`.
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        assert_eq!(clients.connect(&mut sink), 1, "nextClientId starts at 1");
        assert_eq!(
            sink.lines,
            vec![
                "LOG MCP client 1 connected. Total clients: 1",
                "OUT {\"type\":\"mcp_connected\"}",
            ]
        );
        sink.lines.clear();

        handle_chrome_message(
            &clients,
            b"{\"type\":\"tool_response\",\"b\":1,\"a\":2}",
            0.0,
            &mut sink,
        );
        assert_eq!(
            sink.lines,
            vec![
                "LOG Handling Chrome message type: tool_response",
                "LOG Forwarding tool response to 1 MCP clients",
                "SOCK1 len=13 body={\"b\":1,\"a\":2}",
            ]
        );

        // Row 16: a nested value and the `id` both survive verbatim.
        let mut sink = RecSink::default();
        let outcome = handle_chrome_message(
            &clients,
            b"{\"type\":\"tool_response\",\"result\":{\"ok\":true},\"id\":7}",
            0.0,
            &mut sink,
        );
        assert_eq!(outcome, ChromeDispatch::Handled);
        assert_eq!(
            sink.lines[2],
            "SOCK1 len=29 body={\"result\":{\"ok\":true},\"id\":7}"
        );

        // Row 17: two clients get the SAME bytes, and after client 1 closes
        // only client 2 remains, so a later `tool_response` fans out to one.
        let mut sink = RecSink::default();
        assert_eq!(clients.connect(&mut sink), 2);
        sink.lines.clear();
        handle_chrome_message(
            &clients,
            b"{\"type\":\"notification\",\"x\":1}",
            0.0,
            &mut sink,
        );
        assert_eq!(
            sink.lines,
            vec![
                "LOG Handling Chrome message type: notification",
                "LOG Forwarding notification to 2 MCP clients",
                "SOCK1 len=7 body={\"x\":1}",
                "SOCK2 len=7 body={\"x\":1}",
            ]
        );
        assert_eq!(
            sink.client_frames[0].1, sink.client_frames[1].1,
            "one Buffer.concat shared by every client, so byte-identical"
        );
        sink.lines.clear();
        clients.disconnect(1, &mut sink);
        assert_eq!(
            sink.lines,
            vec![
                "LOG MCP client 1 disconnected. Remaining clients: 1",
                "OUT {\"type\":\"mcp_disconnected\"}",
            ]
        );
        sink.lines.clear();
        handle_chrome_message(
            &clients,
            b"{\"type\":\"tool_response\",\"a\":1}",
            0.0,
            &mut sink,
        );
        assert_eq!(
            sink.lines[2], "SOCK2 len=7 body={\"a\":1}",
            "client 1 got nothing"
        );
    }

    #[test]
    fn an_unmodelled_extra_key_survives_the_parse_reserialize_round_trip() {
        // THE divergence this layer exists to prevent #1. `.passthrough()`
        // (`chromeNativeHost.ts:84-90`) keeps every key the schema does not
        // name, and `:300` forwards `message` minus `type` — so a key nobody
        // modelled must still be on the wire, in place, byte-for-byte. A typed
        // struct (`{ result, id }`) would drop `weird` and hang the caller.
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        clients.connect(&mut sink);
        sink.lines.clear();
        sink.chrome_json.clear();
        let outcome = handle_chrome_message(
            &clients,
            b"{\"type\":\"tool_response\",\"result\":7,\"unmodelled\":{\"deep\":[1,\"x\"],\"also\":true},\"id\":\"c1\"}",
            0.0,
            &mut sink,
        );
        assert_eq!(outcome, ChromeDispatch::Handled);
        let (id, frame) = &sink.client_frames[0];
        assert_eq!(*id, 1);
        // Pinned as RAW bytes, header included, so neither the prefix nor the
        // body can drift by a byte unnoticed.
        let expected = br#"{"result":7,"unmodelled":{"deep":[1,"x"],"also":true},"id":"c1"}"#;
        assert_eq!(
            *frame,
            {
                let mut want = (expected.len() as u32).to_le_bytes().to_vec();
                want.extend_from_slice(expected);
                want
            },
            "header declares exactly the body, and the body keeps `unmodelled`"
        );
        assert_eq!(frame[..4], (expected.len() as u32).to_le_bytes());
        assert_eq!(frame.len(), expected.len() + 4);
        assert_eq!(
            frame,
            &frame_bytes(expected),
            "same framing the tests drive with"
        );
    }

    #[test]
    fn a_lone_surrogate_forwards_still_escaped_not_replaced() {
        // THE divergence this layer exists to prevent #2. `chromeq2` D4:
        // inbound `{"type":"tool_response","s":"\ud800x"}` must go out as
        // `{"s":"\ud800x"}` — 15 body bytes, with the surrogate spelled as the
        // seven ASCII characters `\ud800`. A UTF-8-string port has three ways
        // to get this wrong and all three change the byte count: substitute
        // U+FFFD (what the clone did), drop the member, or reject the body at
        // parse time.
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        clients.connect(&mut sink);
        sink.lines.clear();
        let outcome = handle_chrome_message(
            &clients,
            b"{\"type\":\"tool_response\",\"s\":\"\\ud800x\"}",
            0.0,
            &mut sink,
        );
        assert_eq!(outcome, ChromeDispatch::Handled);
        let frame = &sink.client_frames[0].1;
        assert_eq!(frame.len(), 4 + 15, "oracle row D4 is len=15");
        assert_eq!(
            &frame[4..],
            b"{\"s\":\"\\ud800x\"}",
            "the escape is re-emitted, not decoded"
        );
        // And it is still a lone surrogate in the model, not U+FFFD.
        let parsed = js_parse("{\"s\":\"\\ud800x\"}").unwrap();
        assert_eq!(
            parsed.as_object().unwrap()[0].1.as_units().unwrap(),
            &[0xd800u16, 0x78]
        );
    }

    #[test]
    fn forwarded_values_keep_every_js_number_and_key_form() {
        // The D-cases from `chromeq2/gen_extra_cases.mjs`, whose goldens came
        // off the real host: -0 -> 0, 1e400 -> null, index-like keys hoisted,
        // duplicate keys collapsed last-wins, nested empties preserved.
        for (body, want) in [
            // D1
            (
                "{\"type\":\"tool_response\",\"z\":-0,\"one\":1}",
                "{\"z\":0,\"one\":1}",
            ),
            // D2: serde_json ERRORS on this input; legacy forwards `null`.
            (
                "{\"type\":\"tool_response\",\"big\":1e400}",
                "{\"big\":null}",
            ),
            // D3: `2` is an array index and sorts first; `4294967295` and `01`
            // are ordinary string keys and keep insertion order.
            (
                "{\"type\":\"tool_response\",\"b\":1,\"2\":2,\"a\":3,\"4294967295\":9,\"01\":8}",
                "{\"2\":2,\"b\":1,\"a\":3,\"4294967295\":9,\"01\":8}",
            ),
            // D5, D6: shortest-round-trip digits and the 1e21 / 1e-7 forms.
            (
                "{\"type\":\"tool_response\",\"a\":-0.0,\"b\":1.0,\"c\":3.5}",
                "{\"a\":0,\"b\":1,\"c\":3.5}",
            ),
            (
                "{\"type\":\"tool_response\",\"t\":1e-7,\"u\":1e21,\"v\":1e20,\"w\":0.30000000000000004}",
                "{\"t\":1e-7,\"u\":1e+21,\"v\":100000000000000000000,\"w\":0.30000000000000004}",
            ),
            // D7: the notification arm is the same code path with its own log.
            (
                "{\"type\":\"notification\",\"z\":-0,\"big\":1e400}",
                "{\"z\":0,\"big\":null}",
            ),
            // D8
            ("{\"type\":\"tool_response\",\"k\":1,\"k\":2}", "{\"k\":2}"),
            // D9
            (
                "{\"type\":\"tool_response\",\"n\":[[],{},-0,null],\"e\":{}}",
                "{\"n\":[[],{},0,null],\"e\":{}}",
            ),
        ] {
            let mut clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            clients.connect(&mut sink);
            handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut sink);
            let want_line = format!("SOCK1 len={} body={want}", want.len());
            assert_eq!(
                sink.lines.last().map(String::as_str),
                Some(want_line.as_str()),
                "body {body:?}"
            );
        }
    }

    #[test]
    fn tool_response_and_notification_with_no_clients_are_silent() {
        // `:296` / `:318` are a bare `if (this.mcpClients.size > 0)` with no
        // else: no forward, no error frame, and not even the count log. The
        // type log at `:272` DOES happen, since it precedes the switch.
        for (body, kind) in [
            ("{\"type\":\"tool_response\",\"a\":1}", "tool_response"),
            ("{\"type\":\"notification\",\"x\":1}", "notification"),
        ] {
            let clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            assert_eq!(
                handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut sink),
                ChromeDispatch::DroppedNoClients,
                "body {body:?}"
            );
            assert_eq!(
                sink.lines,
                vec![format!("LOG Handling Chrome message type: {kind}")]
            );
            assert!(sink.chrome_json.is_empty(), "nothing goes to Chrome either");
            assert!(sink.client_frames.is_empty());
        }
    }

    #[test]
    fn mcp_socket_frames_match_the_recorded_host_oracle() {
        // Rows 20-32. Everything here is the socket `data` handler: frame it,
        // parse it, and tell CHROME (never the requesting socket).
        let cases: Vec<(&str, Vec<u8>, Vec<&str>)> = vec![
            (
                "row 20 navigate",
                frame_bytes(br#"{"method":"navigate","params":{"url":"https://x"}}"#),
                vec![
                    "LOG Forwarding tool request from MCP client 1: navigate",
                    "OUT {\"type\":\"tool_request\",\"method\":\"navigate\",\"params\":{\"url\":\"https://x\"}}",
                ],
            ),
            (
                "row 21 empty object: method is undefined so the member is dropped",
                frame_bytes(b"{}"),
                vec![
                    "LOG Forwarding tool request from MCP client 1: undefined",
                    "OUT {\"type\":\"tool_request\"}",
                ],
            ),
            (
                "row 22 numeric method keeps its value",
                frame_bytes(br#"{"method":5}"#),
                vec![
                    "LOG Forwarding tool request from MCP client 1: 5",
                    "OUT {\"type\":\"tool_request\",\"method\":5}",
                ],
            ),
            (
                "row 23 nulls are NOT undefined and are emitted",
                frame_bytes(br#"{"method":null,"params":null}"#),
                vec![
                    "LOG Forwarding tool request from MCP client 1: null",
                    "OUT {\"type\":\"tool_request\",\"method\":null,\"params\":null}",
                ],
            ),
            (
                "row 24 body `null` throws on .method and is swallowed",
                frame_bytes(b"null"),
                vec!["LOG Failed to parse tool request from MCP client 1:"],
            ),
            (
                "row 25 unparseable body is swallowed",
                frame_bytes(b"{bad"),
                vec!["LOG Failed to parse tool request from MCP client 1:"],
            ),
            (
                "row 26 body `5` parses, .method is undefined",
                frame_bytes(b"5"),
                vec![
                    "LOG Forwarding tool request from MCP client 1: undefined",
                    "OUT {\"type\":\"tool_request\"}",
                ],
            ),
            (
                "row 27 body `[1,2]` parses, .method is undefined",
                frame_bytes(b"[1,2]"),
                vec![
                    "LOG Forwarding tool request from MCP client 1: undefined",
                    "OUT {\"type\":\"tool_request\"}",
                ],
            ),
            (
                "row 28 object method: coerced for the log, verbatim on the wire",
                frame_bytes(br#"{"method":{"a":1}}"#),
                vec![
                    "LOG Forwarding tool request from MCP client 1: [object Object]",
                    "OUT {\"type\":\"tool_request\",\"method\":{\"a\":1}}",
                ],
            ),
            (
                "D10 params carry the foreign-value shapes too",
                frame_bytes(br#"{"method":"m","params":{"z":-0,"big":1e400,"b":1,"2":2}}"#),
                vec![
                    "LOG Forwarding tool request from MCP client 1: m",
                    "OUT {\"type\":\"tool_request\",\"method\":\"m\",\"params\":{\"2\":2,\"z\":0,\"big\":null,\"b\":1}}",
                ],
            ),
        ];
        for (name, chunk, want) in cases {
            let mut clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            clients.connect(&mut sink);
            sink.lines.clear();
            sink.chrome_json.clear();
            assert_eq!(
                clients.handle_socket_data(1, &chunk, &mut sink),
                None,
                "{name}: no length reject"
            );
            assert_eq!(sink.lines, want, "{name}");
            // `lines` carries the OUT entries too; assert the frames themselves
            // so a sink that logged without emitting could not pass.
            let emitted: Vec<&str> = sink.chrome_json.iter().map(String::as_str).collect();
            let want_json: Vec<&str> = want.iter().filter_map(|l| l.strip_prefix("OUT ")).collect();
            assert_eq!(emitted, want_json, "{name}: frames");
            assert!(
                sink.client_frames.iter().all(|(id, _)| *id != 1),
                "{name}: a tool_request goes to Chrome, never back to its socket"
            );
        }

        // Row 29: two complete frames in ONE chunk are both dispatched, in
        // order — this loop DOES iterate, unlike the reader.
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        clients.connect(&mut sink);
        sink.lines.clear();
        sink.chrome_json.clear();
        let mut both = frame_bytes(br#"{"method":"m1"}"#);
        both.extend_from_slice(&frame_bytes(br#"{"method":"m2"}"#));
        assert_eq!(clients.handle_socket_data(1, &both, &mut sink), None);
        assert_eq!(
            sink.chrome_json,
            vec![
                "{\"type\":\"tool_request\",\"method\":\"m1\"}".to_string(),
                "{\"type\":\"tool_request\",\"method\":\"m2\"}".to_string(),
            ]
        );

        // Row 32: the header and body of ONE frame split across two `data`
        // events, so the buffer has to persist between calls.
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        clients.connect(&mut sink);
        sink.lines.clear();
        sink.chrome_json.clear();
        assert_eq!(
            clients.handle_socket_data(1, &20u32.to_le_bytes(), &mut sink),
            None
        );
        assert!(
            sink.chrome_json.is_empty(),
            "a 4-byte header alone is not a message: :387 breaks the loop"
        );
        assert!(sink.lines.is_empty(), "no length log, no forward log");
        clients.handle_socket_data(1, br#"{"method":"partial"}"#, &mut sink);
        assert_eq!(
            sink.chrome_json,
            vec!["{\"type\":\"tool_request\",\"method\":\"partial\"}".to_string()]
        );
    }

    #[test]
    fn an_invalid_socket_length_destroys_that_socket_only() {
        // Rows 30/31: `length === 0 || length > MAX` logs the length and calls
        // `socket.destroy()` then `return` — so the pending bytes are abandoned
        // and NO frame is emitted for them. The return is `Some(length)` so the
        // wiring knows to close that one transport.
        for (chunk, length) in [
            (0u32.to_le_bytes().to_vec(), 0u32),
            ((17_825_792u32).to_le_bytes().to_vec(), 17_825_792),
        ] {
            let mut clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            let first = clients.connect(&mut sink);
            let second = clients.connect(&mut sink);
            sink.lines.clear();
            sink.chrome_json.clear();
            assert_eq!(
                clients.handle_socket_data(first, &chunk, &mut sink),
                Some(length)
            );
            assert_eq!(
                sink.lines,
                vec![format!(
                    "LOG Invalid message length from MCP client {first}: {length}"
                )]
            );
            assert!(sink.chrome_json.is_empty(), "no reply of any kind");
            // The other client is untouched and still usable.
            sink.lines.clear();
            assert_eq!(
                clients.handle_socket_data(second, &frame_bytes(br#"{"method":"m"}"#), &mut sink),
                None
            );
            assert_eq!(
                sink.chrome_json,
                vec!["{\"type\":\"tool_request\",\"method\":\"m\"}".to_string()]
            );
        }
    }

    #[test]
    fn a_full_round_trip_pumps_stdin_frames_into_dispatch() {
        // The acceptance case: one driven byte sequence through
        // `pump_chrome_stdin`, asserting every outbound frame in order. Covers
        // a header and body split across two chunks, a second frame glued onto
        // the end of a chunk, a forwarded tool_response carrying both
        // divergence shapes, and a clean EOF.
        //
        // Headers are COMPUTED from the bodies (`frame_bytes`) rather than
        // written as literals, so the 4-byte prefixes the test asserts cannot
        // silently disagree with the bodies they declare.
        let status = br#"{"type":"get_status"}"#;
        let response = br#"{"type":"tool_response","result":"ok","unmodelled":[1,-0]}"#;
        let ping = br#"{"type":"ping"}"#;
        let stdin: Vec<Vec<u8>> = vec![
            // Just `get_status`'s 4-byte header, so the first read parks.
            (status.len() as u32).to_le_bytes().to_vec(),
            // Its body, with a whole second frame glued onto the same chunk.
            {
                let mut chunk = status.to_vec();
                chunk.extend_from_slice(&frame_bytes(response));
                chunk
            },
            frame_bytes(ping),
        ];
        let mut cursor = 0usize;
        let mut reader = ChromeMessageReader::new();
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        // A client has to be attached or the tool_response is silently dropped,
        // so connect one first and clear its two trace lines.
        clients.connect(&mut sink);
        sink.lines.clear();
        sink.chrome_json.clear();
        // NOT `move`: `usize` is Copy, so a moving capture would hand the
        // closure its own counter and leave `cursor` at 0 forever, making the
        // assertion below vacuous.
        let mut next_chunk = || {
            let got = stdin.get(cursor).cloned();
            if got.is_some() {
                cursor += 1;
            }
            got
        };
        let end = pump_chrome_stdin(
            &mut reader,
            &mut clients,
            &mut sink,
            &mut || 1_700_000_000_123f64,
            &mut next_chunk,
        );
        assert_eq!(end, ChromePumpEnd::Eof, "the pump ran stdin dry");
        assert_eq!(cursor, 3, "exactly the three chunks were consumed");
        assert_eq!(
            sink.chrome_json,
            vec![
                "{\"type\":\"status_response\",\"native_host_version\":\"1.0.0\"}".to_string(),
                "{\"type\":\"pong\",\"timestamp\":1700000000123}".to_string(),
            ],
            "stdout frames to Chrome, in arrival order"
        );
        assert_eq!(
            sink.client_frames,
            vec![(1, frame_bytes(br#"{"result":"ok","unmodelled":[1,0]}"#))],
            "the unmodelled key is intact and -0 forwarded as 0"
        );
        assert_eq!(
            sink.lines,
            [
                "LOG Handling Chrome message type: get_status",
                "OUT {\"type\":\"status_response\",\"native_host_version\":\"1.0.0\"}",
                "LOG Handling Chrome message type: tool_response",
                "LOG Forwarding tool response to 1 MCP clients",
                "SOCK1 len=34 body={\"result\":\"ok\",\"unmodelled\":[1,0]}",
                "LOG Handling Chrome message type: ping",
                "LOG Responding to ping",
                "OUT {\"type\":\"pong\",\"timestamp\":1700000000123}",
            ]
        );
    }

    #[test]
    fn the_outbound_vocabulary_is_exactly_six_types_and_inbound_is_four() {
        // The two lists people guess wrong. INBOUND is the `switch` at `:274`:
        // `ping` (:275), `get_status` (:286), `tool_response` (:295),
        // `notification` (:317), and `default` (:342) — there is NO
        // `initialize` arm, and nothing else. OUTBOUND is the six `type`
        // literals the file can emit. `status_response`, `pong`,
        // `tool_request`, `mcp_connected`, `mcp_disconnected` and `error` are
        // all REPLY-only: none of them is ever accepted as input, so a host
        // that echoed one back is a bug the switch cannot have by
        // construction — and driving them in here proves they land in
        // `default`, which is the assertion that catches someone "adding
        // symmetry" for a type Chrome never sends.
        let mut inbound_seen = Vec::new();
        for ty in [
            "ping",
            "get_status",
            "tool_response",
            "notification",
            "status_response",
            "pong",
            "tool_request",
            "mcp_connected",
            "mcp_disconnected",
            "error",
            "initialize",
        ] {
            let clients = ChromeMcpClients::new();
            let mut sink = RecSink::default();
            let body = format!("{{\"type\":\"{ty}\"}}");
            let outcome = handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut sink);
            match ty {
                "ping" | "get_status" => assert_eq!(outcome, ChromeDispatch::Handled, "{ty}"),
                "tool_response" | "notification" => {
                    // Handled, but with zero clients the arms emit nothing.
                    assert_eq!(outcome, ChromeDispatch::DroppedNoClients, "{ty}");
                    assert!(sink.chrome_json.is_empty(), "{ty} sent a frame");
                }
                _ => {
                    assert_eq!(outcome, ChromeDispatch::UnknownType, "{ty} was accepted");
                    inbound_seen.push(ty);
                    assert_eq!(
                        sink.chrome_json,
                        vec![format!(
                            "{{\"type\":\"error\",\"error\":\"Unknown message type: {ty}\"}}"
                        )],
                        "{ty}: an unknown type answers with the error frame"
                    );
                }
            }
        }
        assert_eq!(
            inbound_seen,
            vec![
                "status_response",
                "pong",
                "tool_request",
                "mcp_connected",
                "mcp_disconnected",
                "error",
                "initialize",
            ],
            "every reply-only name must fall through, including `initialize`, \
             which is not in legacy's switch at all"
        );

        // And the OUTBOUND set, collected by driving each producer.
        let mut sink = RecSink::default();
        let mut clients = ChromeMcpClients::new();
        let id = clients.connect(&mut sink);
        clients.disconnect(id, &mut sink);
        let mut produced: Vec<String> = sink.chrome_json.iter().map(|j| type_name(j)).collect();
        assert_eq!(
            produced,
            names(&["mcp_connected", "mcp_disconnected"]),
            "connect/disconnect frames, in that order"
        );

        for body in [
            "{\"type\":\"ping\"}",
            "{\"type\":\"get_status\"}",
            "{\"type\":\"nope\"}",
        ] {
            let mut s = RecSink::default();
            handle_chrome_message(&clients, body.as_bytes(), 0.0, &mut s);
            produced.extend(s.chrome_json.iter().map(|j| type_name(j)));
        }
        let mut c2 = ChromeMcpClients::new();
        let mut s2 = RecSink::default();
        c2.connect(&mut s2);
        s2.chrome_json.clear();
        c2.handle_socket_data(1, &frame_bytes(br#"{"method":"m"}"#), &mut s2);
        produced.extend(s2.chrome_json.iter().map(|j| type_name(j)));

        // One MCP client socket write, from the tool_response driven above with
        // a client attached, is the sixth and final shape.
        let mut c3 = ChromeMcpClients::new();
        let mut s3 = RecSink::default();
        c3.connect(&mut s3);
        s3.chrome_json.clear();
        handle_chrome_message(&c3, b"{\"type\":\"tool_response\",\"a\":1}", 0.0, &mut s3);
        assert_eq!(
            s3.chrome_json,
            Vec::<String>::new(),
            "it goes to the socket"
        );
        assert_eq!(s3.client_frames.len(), 1);
        let socket_body = decode_body(&s3.client_frames[0].1);
        assert_eq!(socket_body, "{\"a\":1}");
        assert_eq!(
            js_parse(&socket_body)
                .ok()
                .and_then(|v| v.get("type").and_then(|t| t.as_str())),
            None,
            "the forward carries NO `type` member: `type` is destructured away \
             at :300, so an MCP client that saw one would be reading a key \
             legacy never sends"
        );

        produced.sort();
        produced.dedup();
        assert_eq!(
            produced,
            names(&[
                "error",
                "mcp_connected",
                "mcp_disconnected",
                "pong",
                "status_response",
                "tool_request",
            ]),
            "the complete set of `type` values chromeNativeHost.ts can write"
        );
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn type_name(json: &str) -> String {
        js_parse(json)
            .ok()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()))
            .unwrap_or_else(|| panic!("frame has no string `type`: {json}"))
    }

    fn decode_body(frame: &[u8]) -> String {
        assert!(frame.len() >= 4);
        let declared = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(declared, frame.len() - 4, "header must match the body");
        String::from_utf8(frame[4..].to_vec()).expect("frames are UTF-8 here")
    }

    #[test]
    fn a_bad_stdin_length_ends_the_pump_with_no_frame_at_all() {
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&[0, 0, 0, 0, 9, 9]);
        let mut clients = ChromeMcpClients::new();
        let mut sink = RecSink::default();
        let mut chunks = || Option::<Vec<u8>>::None;
        let end = pump_chrome_stdin(
            &mut reader,
            &mut clients,
            &mut sink,
            &mut || 0.0,
            &mut chunks,
        );
        assert_eq!(end, ChromePumpEnd::InvalidLength(0));
        assert_eq!(sink.chrome_json, Vec::<String>::new(), "no reply at all");
        assert_eq!(sink.lines, vec!["LOG Invalid message length: 0"]);
        // `:480-485` resolves the read and returns; it never touches `closed`.
        // The host stops because the LOOP breaks, not because the reader is
        // closed — so the buffer and the flag are both unchanged, and a caller
        // that read again would log the same length a second time.
        assert!(
            !reader.is_closed(),
            "an out-of-range length is not the `end` event"
        );
        assert_eq!(reader.read(), ChromeRead::InvalidLength(0));

        // Same driver, valid-but-unparseable body: a reply IS sent, and the
        // pump then hits EOF.
        let mut reader = ChromeMessageReader::new();
        reader.push_chunk(&frame_bytes(b"not json"));
        let mut sink = RecSink::default();
        let end = pump_chrome_stdin(
            &mut reader,
            &mut ChromeMcpClients::new(),
            &mut sink,
            &mut || 0.0,
            &mut chunks,
        );
        assert_eq!(end, ChromePumpEnd::Eof);
        assert_eq!(
            sink.chrome_json,
            vec!["{\"type\":\"error\",\"error\":\"Invalid message format\"}".to_string()]
        );
    }
}

// ---------------------------------------------------------------------------
// Native host listener tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod listener_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Chrome's stdout stand-in: a `Write` appending to a buffer a test reads
    /// while the host runs. The frames it captures are the exact bytes
    /// `runChromeNativeHost` would hand Chrome, so the assertions are on the wire.
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuf {
        fn snapshot(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A unique-but-deterministic name for one probe, so a test never collides
    /// with the account's real `claude-mcp-browser-bridge-<user>` pipe/socket.
    fn probe_config(tag: &str) -> ChromeHostConfig {
        ChromeHostConfig {
            platform: ChromePlatform::current(),
            username: format!("doge-probe-{tag}-{}", std::process::id()),
            pid: 4242,
        }
    }

    /// `[u32 LE len][body]`.
    fn framed(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    /// Split a length-prefixed stream back into decoded frame bodies.
    fn decode_frames(bytes: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            let len =
                u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
            if i + 4 + len > bytes.len() {
                break;
            }
            out.push(String::from_utf8_lossy(&bytes[i + 4..i + 4 + len]).into_owned());
            i += 4 + len;
        }
        out
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime")
    }

    /// One driver tick, enough for a spawned accept/reader/writer task to advance.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    #[test]
    fn the_windows_transport_is_a_named_pipe_with_no_pid_in_the_name() {
        // Parity anchor for the exclusive bind: the win32 name is per-USER, not
        // per-process (common.ts:529-532), which is exactly why two hosts collide.
        let cfg = ChromeHostConfig {
            platform: ChromePlatform::Windows,
            username: "alice".into(),
            pid: 4242,
        };
        let path = cfg.socket_path();
        assert_eq!(path, "\\\\.\\pipe\\claude-mcp-browser-bridge-alice");
        assert!(
            !path.contains("4242"),
            "the pipe name must not carry the pid, or a second host would not collide"
        );
    }

    // -- capability 1: the listener, driven through the real transport -------
    // Windows named pipe, in-process.

    #[cfg(windows)]
    #[test]
    fn a_second_host_on_the_same_pipe_name_fails_like_legacy() {
        let cfg = probe_config("dup");
        let out = SharedBuf::default();
        let mut a = ChromeHost::new(cfg.clone(), out.clone());
        let mut b = ChromeHost::new(cfg.clone(), out.clone());
        let rt = runtime();
        rt.block_on(async {
            a.start().await.expect("first bind ok");
            let err = b
                .start()
                .await
                .expect_err("second bind on the same name must fail (legacy: EADDRINUSE)");
            // Divergence kept visible: tokio reports PermissionDenied/raw 5, not
            // libuv's EADDRINUSE. The BEHAVIOUR (exclusive bind) is the parity.
            assert!(
                matches!(err.kind(), std::io::ErrorKind::PermissionDenied)
                    || err.raw_os_error() == Some(5),
                "expected an exclusive-bind refusal, got {err:?}"
            );
            assert!(
                !b.is_running(),
                "a failed start must not mark the host running"
            );
            a.stop().await;
        });
        // runtime torn down, all pipe instances dropped.
        assert_eq!(a.client_count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn host_bridges_socket_client_and_chrome_stdio_in_process() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        let cfg = probe_config("bridge");
        let path = cfg.socket_path();
        let out = SharedBuf::default();
        let mut host = ChromeHost::new(cfg, out.clone());
        let rt = runtime();
        rt.block_on(async {
            host.start().await.expect("start");

            let mut client = ClientOptions::new().open(&path).expect("client open");
            // Wait for the accept loop to run `serve_connection` (id 1 + the
            // `mcp_connected` frame). Poll the count so the next step is not
            // racing an unregistered client.
            for _ in 0..80 {
                if host.client_count() >= 1 {
                    break;
                }
                settle().await;
            }
            assert_eq!(host.client_count(), 1, "the client was accepted");

            // MCP client -> Chrome: a framed tool_request.
            client
                .write_all(&framed(br#"{"method":"navigate","params":{"url":"x"}}"#))
                .await
                .expect("client write");
            let _ = client.flush().await;
            for _ in 0..80 {
                if decode_frames(&out.snapshot())
                    .iter()
                    .any(|f| f.contains("tool_request"))
                {
                    break;
                }
                settle().await;
            }

            // Chrome -> MCP client: one stdin tool_response, then EOF. The pump
            // is fully synchronous, so this dispatch happens before it returns.
            let mut chunks = VecDeque::from(vec![framed(br#"{"type":"tool_response","id":7}"#)]);
            let end = host
                .run_stdio(|| chunks.pop_front(), || 1_700_000_000_123f64)
                .await;
            assert_eq!(end, ChromePumpEnd::Eof);

            // The client must receive the forwarded body (`type` stripped).
            let mut buf = [0u8; 128];
            let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
                .await
                .expect("forwarded frame timed out")
                .expect("client read");
            assert_eq!(decode_frames(&buf[..n]), vec![r#"{"id":7}"#.to_string()]);

            // stop() destroys the client: the read half sees EOF (measured
            // behaviour of dropping a connected pipe).
            host.stop().await;
            let eof = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
                .await
                .expect("client close timed out");
            assert_eq!(eof.unwrap_or(0), 0, "stop() must close the client socket");

            let chrome = decode_frames(&out.snapshot());
            assert!(
                chrome.contains(&r#"{"type":"mcp_connected"}"#.to_string()),
                "connection notified Chrome: {chrome:?}"
            );
            assert!(
                chrome
                    .iter()
                    .any(|f| f.contains("tool_request") && f.contains("navigate")),
                "the MCP request reached Chrome: {chrome:?}"
            );
            assert!(
                chrome.contains(&r#"{"type":"mcp_disconnected"}"#.to_string()),
                "disconnect notified Chrome: {chrome:?}"
            );
        });
        drop(rt);
        drop(host);

        // Name release: with the first host fully gone, an exclusive rebind
        // succeeds — the Windows analogue of `stop()` unlinking the socket.
        let rt2 = runtime();
        rt2.block_on(async {
            let mut c = ChromeHost::new(probe_config("bridge"), SharedBuf::default());
            c.start().await.expect("name released after stop");
            c.stop().await;
        });
    }

    #[test]
    fn the_username_fallback_matches_legacy_get_username() {
        // `USER || USERNAME || 'default'`, empty-is-falsy (common.ts:536-539).
        let pick = |env: &[(&str, &str)]| {
            resolve_username_from_env(|key| {
                env.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
                    .ok_or(std::env::VarError::NotPresent)
            })
        };
        assert_eq!(pick(&[("USER", "alice")]), "alice");
        assert_eq!(pick(&[("USERNAME", "bob")]), "bob");
        assert_eq!(pick(&[]), "default");
        // USER wins over USERNAME
        assert_eq!(pick(&[("USER", "alice"), ("USERNAME", "bob")]), "alice");
        // an empty USER is falsy in JS, so it falls through rather than naming
        // the socket `...-bridge-`
        assert_eq!(pick(&[("USER", ""), ("USERNAME", "bob")]), "bob");
        assert_eq!(pick(&[("USER", "")]), "default");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_stdin_pump_bridges_over_in_memory_duplex() {
        // The form the entrypoint uses (`run_chrome_native_host` with an
        // `AsyncRead` stdin), driven over an in-process duplex — no browser, no
        // network, no real stdin, on every platform. This is the arm's exact
        // call path, minus the OS transport.
        let (chrome_write, host_stdin) = tokio::io::duplex(64);
        let out = SharedBuf::default();
        // A config whose name nobody else owns; platform is irrelevant because
        // start() is not called here (we drive the pump directly).
        let host = ChromeHost::new(probe_config("duplex"), out.clone());
        // Feed Chrome two frames then close stdin, on a sibling task.
        let feeder = tokio::spawn(async move {
            let mut w = chrome_write;
            use tokio::io::AsyncWriteExt;
            w.write_all(&framed(br#"{"type":"get_status"}"#))
                .await
                .unwrap();
            w.write_all(&framed(br#"{"type":"ping"}"#)).await.unwrap();
            let _ = w.flush().await;
            drop(w); // EOF -> the pump returns Eof
        });
        let end = host.run_stdio_async(host_stdin, || 12345f64).await;
        let _ = feeder.await;
        assert_eq!(end, ChromePumpEnd::Eof);
        // Chrome frames are written by the dedicated writer thread; this
        // direct pump call bypasses stop()'s bounded drain wait, so poll
        // the capture buffer like the socket tests do.
        for _ in 0..80 {
            if decode_frames(&out.snapshot()).len() == 2 {
                break;
            }
            settle().await;
        }
        assert_eq!(
            decode_frames(&out.snapshot()),
            vec![
                format!(
                    "{{\"type\":\"status_response\",\"native_host_version\":\"{CHROME_NATIVE_HOST_VERSION}\"}}"
                ),
                "{\"type\":\"pong\",\"timestamp\":12345}".to_string(),
            ],
            "two stdin frames produced exactly two Chrome replies, in order"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_bad_length_over_async_stdin_hangs_without_a_chrome_frame() {
        // The orchestrator's memo case, ported verbatim: an MCP-sized length
        // prefix ends the pump, logs, and sends Chrome NOTHING. Asserting the
        // absence of a frame is the point — a "cleaner" reply here would be a
        // behaviour change from what a browser sees today.
        let (mut chrome_write, host_stdin) = tokio::io::duplex(64);
        let out = SharedBuf::default();
        let host = ChromeHost::new(probe_config("hang"), out.clone());
        let feeder = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            // Declare a body far larger than will ever arrive (1,936,335,483).
            chrome_write
                .write_all(&1_936_335_483u32.to_le_bytes())
                .await
                .unwrap();
            let _ = chrome_write.flush().await;
            // keep stdin open so ONLY the bad length can end the pump
            tokio::time::sleep(Duration::from_millis(60)).await;
        });
        let end = host.run_stdio_async(host_stdin, || 0.0).await;
        assert_eq!(end, ChromePumpEnd::InvalidLength(1_936_335_483));
        assert!(
            out.snapshot().is_empty(),
            "the silent-hang path writes ZERO bytes to Chrome stdout"
        );
        feeder.abort();
    }
}

#[cfg(test)]
mod native_host_install_tests {
    use super::*;
    use std::collections::HashMap;

    const BINARY_PATH: &str =
        "C:\\Users\\alice\\AppData\\Roaming\\Claude Code\\ChromeNativeHost\\chrome-native-host.bat";
    const APP_DATA: &str = "C:\\Users\\alice\\AppData\\Roaming";
    const HOME: &str = "C:\\Users\\alice";

    // Both literals are the exact stdout of bun driving setup.ts's object
    // through `JSON.stringify(manifest, null, 2)` (skipped oracle script kept
    // outside the tree). Lengths are asserted below because a raw-string
    // comparison cannot show an accidental trailing newline.
    const PROD_MANIFEST: &str = r#"{
  "name": "com.anthropic.claude_code_browser_extension",
  "description": "Claude Code Browser Extension Native Host",
  "path": "C:\\Users\\alice\\AppData\\Roaming\\Claude Code\\ChromeNativeHost\\chrome-native-host.bat",
  "type": "stdio",
  "allowed_origins": [
    "chrome-extension://fcoeoabgfenejglbffodgkkbkcdhcgfn/"
  ]
}"#;

    const ANT_MANIFEST: &str = r#"{
  "name": "com.anthropic.claude_code_browser_extension",
  "description": "Claude Code Browser Extension Native Host",
  "path": "C:\\Users\\alice\\AppData\\Roaming\\Claude Code\\ChromeNativeHost\\chrome-native-host.bat",
  "type": "stdio",
  "allowed_origins": [
    "chrome-extension://fcoeoabgfenejglbffodgkkbkcdhcgfn/",
    "chrome-extension://dihbgbndebgnbjfmelmegjepbnkhlgni/",
    "chrome-extension://dngcpimnedloihjnnfngkgjoidhnaolf/"
  ]
}"#;

    #[derive(Default)]
    struct RecordingFs {
        files: HashMap<PathBuf, String>,
        read_paths: Vec<PathBuf>,
        create_calls: Vec<PathBuf>,
        writes: Vec<(PathBuf, String)>,
        fail_create: bool,
        fail_write: bool,
    }

    impl NativeHostManifestFs for RecordingFs {
        fn read_to_string(&mut self, path: &Path) -> Option<String> {
            self.read_paths.push(path.to_path_buf());
            self.files.get(path).cloned()
        }

        fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()> {
            self.create_calls.push(path.to_path_buf());
            if self.fail_create {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated mkdir failure",
                ));
            }
            Ok(())
        }

        fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()> {
            if self.fail_write {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "simulated write failure",
                ));
            }
            self.writes.push((path.to_path_buf(), content.to_owned()));
            self.files.insert(path.to_path_buf(), content.to_owned());
            Ok(())
        }
    }

    struct RecordingRegistry {
        calls: Vec<RegistryCommand>,
        code: i32,
        stderr: String,
    }

    impl Default for RecordingRegistry {
        fn default() -> Self {
            Self {
                calls: Vec::new(),
                code: 0,
                stderr: String::new(),
            }
        }
    }

    impl NativeHostRegistry for RecordingRegistry {
        fn run(&mut self, command: &RegistryCommand) -> RegistryCommandResult {
            self.calls.push(command.clone());
            RegistryCommandResult {
                code: self.code,
                stderr: self.stderr.clone(),
            }
        }
    }

    struct RecordingReconnect {
        installed: bool,
        installed_calls: usize,
        opened: Vec<String>,
    }

    impl Default for RecordingReconnect {
        fn default() -> Self {
            Self {
                installed: true,
                installed_calls: 0,
                opened: Vec::new(),
            }
        }
    }

    impl NativeHostReconnect for RecordingReconnect {
        fn extension_installed(&mut self) -> bool {
            self.installed_calls += 1;
            self.installed
        }

        fn open_reconnect(&mut self, url: &str) {
            self.opened.push(url.to_owned());
        }
    }

    fn normalized(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    fn manifest_path(app_data: Option<&Path>) -> PathBuf {
        windows_native_host_manifest_dir(app_data, Path::new(HOME)).join(NATIVE_HOST_MANIFEST_NAME)
    }

    fn run_install(
        fs: &mut RecordingFs,
        registry: &mut RecordingRegistry,
        reconnect: &mut RecordingReconnect,
        logs: &mut Vec<String>,
        app_data: Option<&Path>,
        is_ant: bool,
    ) -> NativeHostInstallOutcome {
        install_chrome_native_host_manifest_with(
            BINARY_PATH,
            NativeHostInstallOptions {
                app_data,
                home: Path::new(HOME),
                is_ant,
            },
            fs,
            registry,
            reconnect,
            &mut |message| logs.push(message.to_owned()),
        )
    }

    #[test]
    fn prod_manifest_bytes_match_json_stringify_null_2() {
        let manifest = chrome_native_host_manifest(BINARY_PATH, false);
        assert_eq!(manifest, PROD_MANIFEST);
        assert_eq!(manifest.len(), 330, "measured against bun JSON.stringify");
        assert!(
            !manifest.ends_with('\n'),
            "writeFile gets no trailing newline"
        );

        // Key order is the object literal order at setup.ts:199-213.
        let keys = [
            "\"name\"",
            "\"description\"",
            "\"path\"",
            "\"type\"",
            "\"allowed_origins\"",
        ];
        let positions: Vec<usize> = keys
            .iter()
            .map(|key| {
                manifest
                    .find(key)
                    .unwrap_or_else(|| panic!("{key} missing"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{positions:?}"
        );
    }

    #[test]
    fn ant_manifest_bytes_add_the_dev_and_ant_origins() {
        let manifest = chrome_native_host_manifest(BINARY_PATH, true);
        assert_eq!(manifest, ANT_MANIFEST);
        assert_eq!(manifest.len(), 450, "measured against bun JSON.stringify");
        assert!(!manifest.ends_with('\n'));
        let prod = manifest.find(PROD_EXTENSION_ID).unwrap();
        let dev = manifest.find(DEV_EXTENSION_ID).unwrap();
        let ant = manifest.find(ANT_EXTENSION_ID).unwrap();
        assert!(prod < dev && dev < ant, "prod-then-dev-then-ant order");
    }

    #[test]
    fn manifest_dir_prefers_appdata_and_falls_back_to_local() {
        assert_eq!(
            normalized(&windows_native_host_manifest_dir(
                Some(Path::new(APP_DATA)),
                Path::new(HOME)
            )),
            "C:/Users/alice/AppData/Roaming/Claude Code/ChromeNativeHost"
        );
        assert_eq!(
            normalized(&windows_native_host_manifest_dir(None, Path::new(HOME))),
            "C:/Users/alice/AppData/Local/Claude Code/ChromeNativeHost"
        );
    }

    #[test]
    fn second_install_with_identical_bytes_skips_the_write_and_the_reconnect() {
        let mut fs = RecordingFs::default();
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect::default();
        let mut logs = Vec::new();

        let first = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(Path::new(APP_DATA)),
            false,
        );
        assert!(first.manifest_updated);
        assert_eq!(
            first.manifest_path,
            manifest_path(Some(Path::new(APP_DATA)))
        );
        assert_eq!(fs.writes.len(), 1);
        assert_eq!(fs.writes[0].1, PROD_MANIFEST);
        assert_eq!(registry.calls.len(), 7);
        assert_eq!(reconnect.installed_calls, 1);
        assert_eq!(
            reconnect.opened,
            vec![CHROME_EXTENSION_RECONNECT_URL.to_owned()]
        );

        let second = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(Path::new(APP_DATA)),
            false,
        );
        assert!(!second.manifest_updated);
        assert_eq!(second.manifest_path, first.manifest_path);
        assert_eq!(fs.read_paths.len(), 2);
        assert_eq!(fs.writes.len(), 1, "content match skips writeFile");
        assert_eq!(fs.create_calls.len(), 1, "mkdir is inside the write branch");
        assert_eq!(registry.calls.len(), 14, "registry runs on every install");
        assert_eq!(reconnect.installed_calls, 1, "reconnect only on update");
        assert_eq!(reconnect.opened.len(), 1);
    }

    #[test]
    fn stale_manifest_is_rewritten() {
        let app_data = Path::new(APP_DATA);
        let mut fs = RecordingFs::default();
        fs.files
            .insert(manifest_path(Some(app_data)), "{\"stale\":true}".to_owned());
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect {
            installed: false,
            ..Default::default()
        };
        let mut logs = Vec::new();

        let outcome = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(app_data),
            false,
        );
        assert!(outcome.manifest_updated);
        assert_eq!(fs.writes.len(), 1);
        assert_eq!(fs.writes[0].1, PROD_MANIFEST);
    }

    #[test]
    fn write_failure_is_logged_not_thrown_and_registry_still_runs() {
        let app_data = Path::new(APP_DATA);
        let mut fs = RecordingFs {
            fail_write: true,
            ..Default::default()
        };
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect::default();
        let mut logs = Vec::new();

        let outcome = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(app_data),
            false,
        );
        assert!(!outcome.manifest_updated);
        assert!(fs.writes.is_empty());
        assert_eq!(
            fs.create_calls,
            vec![
                manifest_path(Some(app_data))
                    .parent()
                    .unwrap()
                    .to_path_buf()
            ]
        );
        assert_eq!(registry.calls.len(), 7, "registry is unconditional");
        assert_eq!(reconnect.installed_calls, 0);
        assert_eq!(
            logs[0],
            format!(
                "[Claude in Chrome] Failed to install manifest at {}: simulated write failure",
                manifest_path(Some(app_data)).display()
            )
        );
        assert_eq!(
            logs.iter()
                .filter(|line| line.starts_with("[Claude in Chrome] Registered native host for "))
                .count(),
            7
        );
    }

    #[test]
    fn directory_creation_failure_is_logged_and_skips_the_write() {
        let app_data = Path::new(APP_DATA);
        let mut fs = RecordingFs {
            fail_create: true,
            ..Default::default()
        };
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect::default();
        let mut logs = Vec::new();

        let outcome = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(app_data),
            false,
        );
        assert!(!outcome.manifest_updated);
        assert_eq!(fs.create_calls.len(), 1);
        assert!(fs.writes.is_empty(), "mkdir failure skips writeFile");
        assert!(
            logs.iter()
                .any(|line| line.contains("[Claude in Chrome] Failed to install manifest at"))
        );
        assert!(
            logs.iter()
                .any(|line| line.contains("simulated mkdir failure"))
        );
    }

    #[test]
    fn reconnect_page_is_skipped_when_the_extension_is_not_installed() {
        let mut fs = RecordingFs::default();
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect {
            installed: false,
            ..Default::default()
        };
        let mut logs = Vec::new();

        let outcome = run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(Path::new(APP_DATA)),
            false,
        );
        assert!(outcome.manifest_updated);
        assert_eq!(reconnect.installed_calls, 1);
        assert!(reconnect.opened.is_empty());
        assert!(logs.iter().any(|line| line ==
            "[Claude in Chrome] First-time install detected, but extension not installed, skipping reconnect"));
    }

    #[test]
    fn registry_commands_are_reg_add_for_all_seven_browsers_in_detection_order() {
        let path = manifest_path(Some(Path::new(APP_DATA)));
        let commands = windows_native_host_registry_commands(&path);
        assert_eq!(commands.len(), 7);
        assert_eq!(
            commands
                .iter()
                .map(|(browser, _)| *browser)
                .collect::<Vec<_>>(),
            BROWSER_DETECTION_ORDER.to_vec()
        );

        let expected: [(&str, &str); 7] = [
            (
                "chrome",
                r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
            ),
            (
                "brave",
                r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
            ),
            ("arc", r"HKCU\Software\ArcBrowser\Arc\NativeMessagingHosts"),
            ("edge", r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts"),
            ("chromium", r"HKCU\Software\Chromium\NativeMessagingHosts"),
            ("vivaldi", r"HKCU\Software\Vivaldi\NativeMessagingHosts"),
            (
                "opera",
                r"HKCU\Software\Opera Software\Opera Stable\NativeMessagingHosts",
            ),
        ];
        let path = path.to_string_lossy();
        for ((browser, command), (name, key)) in commands.iter().zip(expected) {
            assert_eq!(browser.as_str(), name);
            assert_eq!(command.program, "reg");
            let full_key = format!(r"{key}\{NATIVE_HOST_IDENTIFIER}");
            let expected_args = [
                "add",
                full_key.as_str(),
                "/ve",
                "/t",
                "REG_SZ",
                "/d",
                path.as_ref(),
                "/f",
            ]
            .map(str::to_owned);
            assert_eq!(command.args, expected_args, "{name}");
        }
    }

    #[test]
    fn injected_registry_runner_records_every_command_and_logs_success() {
        let mut fs = RecordingFs::default();
        let mut registry = RecordingRegistry::default();
        let mut reconnect = RecordingReconnect::default();
        let mut logs = Vec::new();

        run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(Path::new(APP_DATA)),
            false,
        );

        assert_eq!(registry.calls.len(), 7);
        assert_eq!(
            registry.calls[0].args[1],
            format!(r"HKCU\Software\Google\Chrome\NativeMessagingHosts\{NATIVE_HOST_IDENTIFIER}")
        );
        assert_eq!(
            registry.calls[6].args[1],
            format!(
                r"HKCU\Software\Opera Software\Opera Stable\NativeMessagingHosts\{NATIVE_HOST_IDENTIFIER}"
            )
        );
        let success_logs: Vec<&String> = logs
            .iter()
            .filter(|line| line.starts_with("[Claude in Chrome] Registered native host for "))
            .collect();
        assert_eq!(success_logs.len(), 7);
        assert!(success_logs[0].ends_with(": HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.anthropic.claude_code_browser_extension"));
    }

    #[test]
    fn registry_failure_is_logged_with_stderr_and_does_not_abort_the_loop() {
        let mut fs = RecordingFs::default();
        let mut registry = RecordingRegistry {
            code: 1,
            stderr: "access denied".to_owned(),
            ..Default::default()
        };
        let mut reconnect = RecordingReconnect::default();
        let mut logs = Vec::new();

        run_install(
            &mut fs,
            &mut registry,
            &mut reconnect,
            &mut logs,
            Some(Path::new(APP_DATA)),
            false,
        );

        assert_eq!(registry.calls.len(), 7);
        assert_eq!(
            logs.iter()
                .filter(|line| line
                    .starts_with("[Claude in Chrome] Failed to register native host for "))
                .count(),
            7
        );
        assert!(
            logs.iter()
                .all(|line| !line.starts_with("[Claude in Chrome] Registered native host")),
            "{logs:?}"
        );
        assert!(
            logs.iter()
                .filter(|line| line
                    .starts_with("[Claude in Chrome] Failed to register native host for "))
                .all(|line| line.ends_with("in Windows registry: access denied")),
            "{logs:?}"
        );
        assert_eq!(
            reconnect.installed_calls, 1,
            "a registry failure is not fatal"
        );
    }

    #[test]
    fn detect_available_browser_takes_the_first_existing_data_dir() {
        let paths = vec![
            (ChromiumBrowser::Chrome, PathBuf::from("C:\\chrome")),
            (ChromiumBrowser::Brave, PathBuf::from("C:\\brave")),
        ];
        assert_eq!(
            detect_available_browser(&paths, |path| path.ends_with("brave")),
            Some(ChromiumBrowser::Brave)
        );
        assert_eq!(detect_available_browser(&paths, |_| false), None);
    }
}

// ---------------------------------------------------------------------------
// setup.ts enable/wrapper/composition tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod chrome_setup_tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct RecordingWrapperFs {
        existing: HashMap<PathBuf, String>,
        create_dir_error: Option<std::io::ErrorKind>,
        write_error: Option<std::io::ErrorKind>,
        created_dirs: Vec<PathBuf>,
        writes: Vec<(PathBuf, String)>,
        reads: Vec<PathBuf>,
    }

    impl NativeHostWrapperFs for RecordingWrapperFs {
        fn read_to_string(&mut self, path: &Path) -> Option<String> {
            self.reads.push(path.to_path_buf());
            self.existing.get(path).cloned()
        }

        fn create_dir_all(&mut self, path: &Path) -> std::io::Result<()> {
            self.created_dirs.push(path.to_path_buf());
            match self.create_dir_error {
                Some(kind) => Err(std::io::Error::new(kind, "mkdir failed")),
                None => Ok(()),
            }
        }

        fn write(&mut self, path: &Path, content: &str) -> std::io::Result<()> {
            match self.write_error {
                Some(kind) => Err(std::io::Error::new(kind, "write failed")),
                None => {
                    self.existing.insert(path.to_path_buf(), content.to_owned());
                    self.writes.push((path.to_path_buf(), content.to_owned()));
                    Ok(())
                }
            }
        }
    }

    fn exec() -> PathBuf {
        PathBuf::from(r"C:\Tools\codeness.exe")
    }

    fn home() -> PathBuf {
        PathBuf::from(r"C:\Users\alice\.codeness")
    }

    fn wrapper_path() -> PathBuf {
        home().join("chrome").join("chrome-native-host.bat")
    }

    fn manifest_path() -> PathBuf {
        PathBuf::from(
            r"C:\Users\alice\AppData\Local\Claude Code\ChromeNativeHost\com.anthropic.claude_code_browser_extension.json",
        )
    }

    fn install_outcome(updated: bool) -> NativeHostInstallOutcome {
        NativeHostInstallOutcome {
            manifest_path: manifest_path(),
            manifest_updated: updated,
        }
    }

    fn run_setup(
        fs: &mut RecordingWrapperFs,
        installer: &mut dyn FnMut(&str) -> NativeHostInstallOutcome,
        bypass_permissions: bool,
        logs: &mut Vec<String>,
    ) -> ChromeSetupOutcome {
        setup_claude_in_chrome_with(
            ChromeSetupOptions {
                exec_path: &exec(),
                config_home: &home(),
                bypass_permissions,
            },
            fs,
            installer,
            &mut |message| logs.push(message.to_owned()),
        )
    }

    fn fixed_env(value: Option<&str>) -> impl Fn(&str) -> Option<String> {
        let value = value.map(str::to_owned);
        move |name| {
            if name == CHROME_ENABLE_ENV {
                value.clone()
            } else {
                None
            }
        }
    }

    #[test]
    fn enable_gate_matches_the_legacy_truth_table() {
        // (flag, non-interactive, CLAUDE_CODE_ENABLE_CFC, config default, expected)
        let cases = [
            (Some(true), true, None, None, true),
            (Some(true), true, Some("0"), Some(false), true),
            (Some(false), false, Some("1"), Some(true), false),
            (Some(false), true, None, Some(true), false),
            (None, true, Some("1"), Some(true), false),
            (None, false, Some("1"), None, true),
            (None, false, Some(" TRUE "), None, true),
            (None, false, Some("on"), Some(false), true),
            (None, false, Some("off"), Some(true), false),
            (None, false, Some("false"), Some(true), false),
            (None, false, Some(""), Some(true), true),
            (None, false, Some("2"), Some(false), false),
            (None, false, Some("2"), Some(true), true),
            (None, false, None, Some(true), true),
            (None, false, None, Some(false), false),
            (None, false, None, None, false),
        ];
        for (flag, non_interactive, env, config, expected) in cases {
            assert_eq!(
                should_enable_claude_in_chrome(flag, non_interactive, fixed_env(env), config),
                expected,
                "flag={flag:?} non_interactive={non_interactive} env={env:?} config={config:?}"
            );
        }
    }

    #[test]
    fn auto_enable_gate_matches_the_legacy_truth_table() {
        // interactive && cached extension && (ant || cached GrowthBook flag)
        assert!(should_auto_enable_claude_in_chrome(true, true, true, false));
        assert!(should_auto_enable_claude_in_chrome(true, true, false, true));
        assert!(!should_auto_enable_claude_in_chrome(
            true, true, false, false
        ));
        assert!(!should_auto_enable_claude_in_chrome(
            false, true, true, true
        ));
        assert!(!should_auto_enable_claude_in_chrome(
            true, false, true, true
        ));
    }

    #[test]
    fn cached_extension_value_is_returned_before_the_scan_but_positive_scans_are_saved() {
        // Unset cache: the immediate answer is false even though the scan finds
        // it; the positive detection is persisted for the next session.
        let scans = Cell::new(0);
        let saves = Cell::new(0);
        let result = cached_chrome_extension_installed(
            None,
            || {
                scans.set(scans.get() + 1);
                true
            },
            || saves.set(saves.get() + 1),
        );
        assert!(
            !result,
            "the cached (absent) value is what this call returns"
        );
        assert_eq!(scans.get(), 1);
        assert_eq!(saves.get(), 1);

        // Already cached positive: the scan still runs, but there is nothing to
        // persist.
        let scans = Cell::new(0);
        let saves = Cell::new(0);
        let result = cached_chrome_extension_installed(
            Some(true),
            || {
                scans.set(scans.get() + 1);
                true
            },
            || saves.set(saves.get() + 1),
        );
        assert!(result);
        assert_eq!(scans.get(), 1);
        assert_eq!(saves.get(), 0);

        // A negative scan is never cached, and a stale positive stays positive
        // for this call (the documented trade-off).
        let scans = Cell::new(0);
        let saves = Cell::new(0);
        let result = cached_chrome_extension_installed(
            Some(true),
            || {
                scans.set(scans.get() + 1);
                false
            },
            || saves.set(saves.get() + 1),
        );
        assert!(result);
        assert_eq!(saves.get(), 0);

        let scans = Cell::new(0);
        let saves = Cell::new(0);
        let result = cached_chrome_extension_installed(
            None,
            || {
                scans.set(scans.get() + 1);
                false
            },
            || saves.set(saves.get() + 1),
        );
        assert!(!result);
        assert_eq!(scans.get(), 1);
        assert_eq!(saves.get(), 0);
    }

    #[test]
    fn wrapper_script_matches_the_measured_legacy_bytes() {
        // Measured with bun against setup.ts:316-327's template; 162 chars
        // including the trailing newline. The command itself quotes the
        // executable path and carries the native-host flag.
        let command = r#""C:\Program Files\CodeNess\codeness.exe" --chrome-native-host"#;
        let script = chrome_wrapper_script(command);
        assert_eq!(
            script,
            "@echo off\nREM Chrome native host wrapper script\nREM Generated by Claude Code - do not edit manually\n\"C:\\Program Files\\CodeNess\\codeness.exe\" --chrome-native-host\n"
        );
        assert_eq!(script.len(), 162);
        assert!(script.ends_with('\n'));
    }

    #[test]
    fn wrapper_path_is_the_config_home_chrome_directory() {
        assert_eq!(chrome_wrapper_path(&home()), wrapper_path());
    }

    #[test]
    fn matching_wrapper_bytes_are_not_rewritten() {
        let mut fs = RecordingWrapperFs::default();
        let mut logs = Vec::new();
        let command = r#""C:\Tools\codeness.exe" --chrome-native-host"#;
        let first = create_chrome_wrapper_script_with(&command, &home(), &mut fs, &mut |message| {
            logs.push(message.to_owned())
        })
        .expect("first wrapper");
        assert_eq!(first, wrapper_path());
        assert_eq!(fs.created_dirs, vec![home().join("chrome")]);
        assert_eq!(fs.writes.len(), 1);
        assert_eq!(logs.len(), 1);

        let mut logs = Vec::new();
        let second =
            create_chrome_wrapper_script_with(&command, &home(), &mut fs, &mut |message| {
                logs.push(message.to_owned())
            })
            .expect("second wrapper");
        assert_eq!(second, wrapper_path());
        assert_eq!(fs.writes.len(), 1, "identical bytes must skip the write");
        assert_eq!(fs.created_dirs.len(), 1, "the directory is not re-created");
        assert!(logs.is_empty(), "the creation line is only logged once");
    }

    #[test]
    fn stale_wrapper_content_is_rewritten() {
        let mut fs = RecordingWrapperFs::default();
        fs.existing.insert(wrapper_path(), "old wrapper".to_owned());
        let mut logs = Vec::new();
        let command = r#""C:\Tools\codeness.exe" --chrome-native-host"#;
        let path = create_chrome_wrapper_script_with(&command, &home(), &mut fs, &mut |message| {
            logs.push(message.to_owned())
        })
        .expect("wrapper");
        assert_eq!(path, wrapper_path());
        assert_eq!(fs.writes.len(), 1);
        assert_eq!(
            fs.writes[0].1,
            chrome_wrapper_script(command),
            "the stale file is replaced with the generated bytes"
        );
        assert_eq!(logs.len(), 1);
    }

    #[test]
    fn wrapper_directory_failure_skips_the_write() {
        let mut fs = RecordingWrapperFs {
            create_dir_error: Some(std::io::ErrorKind::PermissionDenied),
            ..Default::default()
        };
        let mut logs = Vec::new();
        let error = create_chrome_wrapper_script_with(
            "\"C:\\Tools\\codeness.exe\" --chrome-native-host",
            &home(),
            &mut fs,
            &mut |message| logs.push(message.to_owned()),
        )
        .expect_err("mkdir must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(fs.writes.is_empty());
        assert!(
            logs.is_empty(),
            "legacy logs the chain's catch, not a mkdir line"
        );
    }

    #[test]
    fn wrapper_write_failure_is_returned_without_a_creation_log() {
        let mut fs = RecordingWrapperFs {
            write_error: Some(std::io::ErrorKind::Other),
            ..Default::default()
        };
        let mut logs = Vec::new();
        let error = create_chrome_wrapper_script_with(
            "\"C:\\Tools\\codeness.exe\" --chrome-native-host",
            &home(),
            &mut fs,
            &mut |message| logs.push(message.to_owned()),
        )
        .expect_err("write must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(fs.writes.is_empty());
        assert!(logs.is_empty());
    }

    #[test]
    fn setup_returns_the_legacy_mcp_shape_and_calls_the_installer_once() {
        let mut fs = RecordingWrapperFs::default();
        let mut installs = Vec::new();
        let mut logs = Vec::new();
        let outcome = run_setup(
            &mut fs,
            &mut |path| {
                installs.push(path.to_owned());
                install_outcome(true)
            },
            false,
            &mut logs,
        );

        assert_eq!(
            installs,
            vec![wrapper_path().to_string_lossy().into_owned()],
            "the installer receives the wrapper path exactly once"
        );
        assert_eq!(
            outcome.wrapper_path.as_deref(),
            Some(wrapper_path().as_path())
        );
        assert!(outcome.wrapper_error.is_none());
        assert_eq!(outcome.install.as_ref(), Some(&install_outcome(true)));
        assert_eq!(outcome.mcp_server.name, CLAUDE_IN_CHROME_MCP_SERVER_NAME);
        assert_eq!(outcome.mcp_server.server_type, "stdio");
        assert_eq!(outcome.mcp_server.command, r"C:\Tools\codeness.exe");
        assert_eq!(outcome.mcp_server.args, ["--claude-in-chrome-mcp"]);
        assert_eq!(outcome.mcp_server.scope, "dynamic");
        assert!(outcome.mcp_server.env.is_empty());
        assert_eq!(outcome.allowed_tools.len(), 17);
        assert_eq!(outcome.allowed_tools[0], "mcp__claude-in-chrome__navigate");
        assert_eq!(
            outcome.allowed_tools[16],
            "mcp__claude-in-chrome__update_plan"
        );
        assert!(
            outcome
                .system_prompt
                .starts_with("# Claude in Chrome browser automation")
        );
        assert_eq!(
            js_stringify(&outcome.mcp_server.to_json()),
            r#"{"type":"stdio","command":"C:\\Tools\\codeness.exe","args":["--claude-in-chrome-mcp"],"scope":"dynamic"}"#
        );
    }

    #[test]
    fn bypass_permissions_adds_the_legacy_env_entry() {
        let mut fs = RecordingWrapperFs::default();
        let mut logs = Vec::new();
        let outcome = run_setup(&mut fs, &mut |_| install_outcome(false), true, &mut logs);
        assert_eq!(
            outcome.mcp_server.env,
            vec![(
                CHROME_PERMISSION_MODE_ENV.to_owned(),
                "skip_all_permission_checks".to_owned()
            )]
        );
        assert_eq!(
            js_stringify(&outcome.mcp_server.to_json()),
            r#"{"type":"stdio","command":"C:\\Tools\\codeness.exe","args":["--claude-in-chrome-mcp"],"scope":"dynamic","env":{"CLAUDE_CHROME_PERMISSION_MODE":"skip_all_permission_checks"}}"#
        );
    }

    #[test]
    fn wrapper_failure_skips_the_installer_but_keeps_the_mcp_entry() {
        let mut fs = RecordingWrapperFs {
            write_error: Some(std::io::ErrorKind::PermissionDenied),
            ..Default::default()
        };
        let mut installs = 0;
        let mut logs = Vec::new();
        let outcome = run_setup(
            &mut fs,
            &mut |_| {
                installs += 1;
                install_outcome(true)
            },
            false,
            &mut logs,
        );
        assert_eq!(
            installs, 0,
            "a rejected wrapper must not reach the installer"
        );
        assert!(outcome.install.is_none());
        assert!(outcome.wrapper_path.is_none());
        assert!(
            outcome
                .wrapper_error
                .as_deref()
                .is_some_and(|error| error.contains("write failed"))
        );
        // Legacy returns the mcpConfig before the wrapper promise settles, so a
        // failed install never removes the advertised entry.
        assert_eq!(outcome.mcp_server.name, CLAUDE_IN_CHROME_MCP_SERVER_NAME);
        assert_eq!(outcome.allowed_tools.len(), 17);
        assert!(
            logs.iter().any(
                |line| line == "[Claude in Chrome] Failed to install native host: write failed"
            )
        );
    }

    #[test]
    fn repeated_setup_is_idempotent_on_the_wrapper_but_still_calls_the_installer() {
        let mut fs = RecordingWrapperFs::default();
        let mut installs = 0;
        let mut logs = Vec::new();
        for _ in 0..2 {
            let outcome = run_setup(
                &mut fs,
                &mut |_| {
                    installs += 1;
                    install_outcome(false)
                },
                false,
                &mut logs,
            );
            assert!(outcome.wrapper_error.is_none());
        }
        assert_eq!(fs.writes.len(), 1, "second call reuses the wrapper bytes");
        assert_eq!(installs, 2, "legacy always re-runs the installer chain");
        assert_eq!(
            logs.iter()
                .filter(|line| line.starts_with("[Claude in Chrome] Created"))
                .count(),
            1
        );
    }

    #[test]
    fn setup_report_names_the_entry_and_the_install_state() {
        let mut fs = RecordingWrapperFs::default();
        let mut logs = Vec::new();
        let outcome = run_setup(&mut fs, &mut |_| install_outcome(true), false, &mut logs);
        let report = chrome_setup_report(&outcome, ChromeEnableMode::Explicit);
        assert!(
            report.contains("Claude in Chrome setup (explicit): wrapper "),
            "{report}"
        );
        assert!(report.contains("(changed this run: yes)"), "{report}");
        assert!(
            report.contains(
                r#"MCP server advertised: {"type":"stdio","command":"C:\\Tools\\codeness.exe","args":["--claude-in-chrome-mcp"],"scope":"dynamic"}"#
            ),
            "{report}"
        );
        assert!(report.contains("Allowed tools: 17"), "{report}");
        let auto = chrome_setup_report(&outcome, ChromeEnableMode::Auto);
        assert!(auto.contains("(auto-enabled)"), "{auto}");
    }

    #[test]
    fn setup_report_marks_a_wrapper_failure_but_still_advertises_the_entry() {
        let mut fs = RecordingWrapperFs {
            create_dir_error: Some(std::io::ErrorKind::PermissionDenied),
            ..Default::default()
        };
        let mut logs = Vec::new();
        let outcome = run_setup(&mut fs, &mut |_| install_outcome(true), false, &mut logs);
        let report = chrome_setup_report(&outcome, ChromeEnableMode::Explicit);
        assert!(
            report.contains("failed: mkdir failed. The native host was not installed."),
            "{report}"
        );
        assert!(report.contains("MCP server advertised:"), "{report}");
    }

    fn startup_outcome() -> ChromeSetupOutcome {
        ChromeSetupOutcome {
            mcp_server: chrome_mcp_server_config(&exec(), false),
            allowed_tools: chrome_allowed_tools(),
            system_prompt: chrome_system_prompt(),
            wrapper_path: Some(wrapper_path()),
            wrapper_error: None,
            install: Some(install_outcome(true)),
        }
    }

    #[test]
    fn startup_gate_matches_the_legacy_truth_table() {
        // (flag, non-interactive, subscriber, env, config default, cached
        //  extension, feature, ant, expected mode)
        let cases: &[(
            Option<bool>,
            bool,
            bool,
            Option<&str>,
            Option<bool>,
            Option<bool>,
            bool,
            bool,
            Option<ChromeEnableMode>,
        )] = &[
            (
                Some(true),
                true,
                true,
                None,
                None,
                None,
                false,
                false,
                Some(ChromeEnableMode::Explicit),
            ),
            (
                Some(true),
                true,
                false,
                Some("0"),
                Some(false),
                None,
                false,
                false,
                None,
            ),
            (
                Some(false),
                false,
                true,
                Some("1"),
                Some(true),
                None,
                false,
                false,
                None,
            ),
            (
                None,
                false,
                true,
                Some("1"),
                None,
                None,
                false,
                false,
                Some(ChromeEnableMode::Explicit),
            ),
            (
                None,
                false,
                true,
                None,
                Some(true),
                None,
                false,
                false,
                Some(ChromeEnableMode::Explicit),
            ),
            (
                None,
                true,
                true,
                Some("1"),
                Some(true),
                None,
                false,
                false,
                None,
            ),
            (
                None,
                false,
                false,
                Some("1"),
                None,
                None,
                false,
                false,
                None,
            ),
            (
                None,
                false,
                false,
                None,
                None,
                Some(true),
                false,
                true,
                Some(ChromeEnableMode::Auto),
            ),
            (
                None,
                false,
                false,
                None,
                None,
                Some(true),
                true,
                false,
                Some(ChromeEnableMode::Auto),
            ),
            (
                None,
                false,
                false,
                None,
                None,
                Some(true),
                false,
                false,
                None,
            ),
            (
                // The stale-cache rule: a scan finding the extension is
                // persisted but the CURRENT call still returns the cached
                // `false`, so auto-enable cannot fire this session.
                None,
                false,
                false,
                None,
                None,
                Some(false),
                true,
                true,
                None,
            ),
            (
                None,
                false,
                true,
                Some("1"),
                None,
                Some(true),
                true,
                true,
                Some(ChromeEnableMode::Explicit),
            ),
        ];
        for (
            flag,
            non_interactive,
            subscriber,
            env_value,
            config_default,
            cached,
            feature,
            is_ant,
            expected,
        ) in cases
        {
            let mut env = |name: &str| {
                if name == CHROME_ENABLE_ENV {
                    env_value.map(str::to_owned)
                } else {
                    None
                }
            };
            let scans = Cell::new(0);
            let saves = Cell::new(0);
            let mut scan = || {
                scans.set(scans.get() + 1);
                true
            };
            let mut save = || saves.set(saves.get() + 1);
            let mut setups = 0;
            let mut logs = Vec::new();
            let wiring = chrome_startup_wiring(
                ChromeStartupInputs {
                    chrome_flag: *flag,
                    non_interactive: *non_interactive,
                    subscriber: *subscriber,
                    is_ant: *is_ant,
                    config_default_enabled: *config_default,
                    cached_extension_installed: *cached,
                    feature_enabled: *feature,
                    env: &mut env,
                    scan: &mut scan,
                    save_positive: &mut save,
                },
                &mut || {
                    setups += 1;
                    Ok(startup_outcome())
                },
                &mut |line| logs.push(line.to_owned()),
            )
            .expect("injected setup cannot fail");
            assert_eq!(
                wiring.as_ref().map(|wiring| wiring.mode),
                *expected,
                "flag={flag:?} non_interactive={non_interactive} subscriber={subscriber} \
                 env={env_value:?} config={config_default:?} cached={cached:?} feature={feature} \
                 ant={is_ant}"
            );
            assert_eq!(
                setups,
                usize::from(expected.is_some()),
                "setup must run exactly once when a gate holds, and never otherwise"
            );
            assert_eq!(
                scans.get(),
                u32::from(*expected != Some(ChromeEnableMode::Explicit)),
                "only an explicit enable short-circuits the auto-enable scan"
            );
            let catalogues_positive =
                *expected != Some(ChromeEnableMode::Explicit) && cached != &Some(true);
            assert_eq!(
                saves.get(),
                u32::from(catalogues_positive),
                "a positive scan is persisted unless the cache already held true"
            );
            assert!(logs.is_empty(), "{logs:?}");
        }
    }

    #[test]
    fn explicit_startup_injects_the_entry_tools_and_base_prompt() {
        let mut env = |_: &str| None;
        let mut scan = || panic!("explicit enable must not scan");
        let mut save = || panic!("explicit enable must not persist the scan cache");
        let mut logs = Vec::new();
        let wiring = chrome_startup_wiring(
            ChromeStartupInputs {
                chrome_flag: Some(true),
                non_interactive: true,
                subscriber: true,
                is_ant: false,
                config_default_enabled: None,
                cached_extension_installed: None,
                feature_enabled: false,
                env: &mut env,
                scan: &mut scan,
                save_positive: &mut save,
            },
            &mut || Ok(startup_outcome()),
            &mut |line| logs.push(line.to_owned()),
        )
        .expect("injected setup cannot fail")
        .expect("an explicit enable must wire the session");
        assert_eq!(wiring.mode, ChromeEnableMode::Explicit);
        assert_eq!(wiring.mcp_server.name, CLAUDE_IN_CHROME_MCP_SERVER_NAME);
        assert_eq!(
            js_stringify(&wiring.mcp_server.to_json()),
            r#"{"type":"stdio","command":"C:\\Tools\\codeness.exe","args":["--claude-in-chrome-mcp"],"scope":"dynamic"}"#
        );
        assert_eq!(wiring.allowed_tools, chrome_allowed_tools());
        assert_eq!(wiring.allowed_tools.len(), 17);
        assert_eq!(wiring.prompt_append, chrome_system_prompt());
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn auto_startup_injects_the_entry_and_only_the_skill_hint() {
        let mut env = |_: &str| None;
        let mut scan = || true;
        let saves = Cell::new(0);
        let mut save = || saves.set(saves.get() + 1);
        let mut logs = Vec::new();
        let wiring = chrome_startup_wiring(
            ChromeStartupInputs {
                chrome_flag: None,
                non_interactive: false,
                subscriber: false,
                is_ant: true,
                config_default_enabled: Some(false),
                cached_extension_installed: Some(true),
                feature_enabled: false,
                env: &mut env,
                scan: &mut scan,
                save_positive: &mut save,
            },
            &mut || Ok(startup_outcome()),
            &mut |line| logs.push(line.to_owned()),
        )
        .expect("injected setup cannot fail")
        .expect("an ant session with the extension auto-enables");
        assert_eq!(wiring.mode, ChromeEnableMode::Auto);
        assert_eq!(
            js_stringify(&wiring.mcp_server.to_json()),
            r#"{"type":"stdio","command":"C:\\Tools\\codeness.exe","args":["--claude-in-chrome-mcp"],"scope":"dynamic"}"#
        );
        assert!(
            wiring.allowed_tools.is_empty(),
            "auto-enable grants no tools"
        );
        assert_eq!(wiring.prompt_append, CLAUDE_IN_CHROME_SKILL_HINT);
        assert_eq!(saves.get(), 0, "a cached positive is not written again");
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn disabled_startup_runs_no_setup() {
        let mut env = |name: &str| {
            if name == CHROME_ENABLE_ENV {
                Some("1".to_owned())
            } else {
                None
            }
        };
        let mut scan = || false;
        let mut save = || panic!("a negative scan must not persist");
        let mut setups = 0;
        let mut logs = Vec::new();
        let wiring = chrome_startup_wiring(
            ChromeStartupInputs {
                chrome_flag: Some(false),
                non_interactive: false,
                subscriber: true,
                is_ant: false,
                config_default_enabled: Some(true),
                cached_extension_installed: Some(true),
                feature_enabled: false,
                env: &mut env,
                scan: &mut scan,
                save_positive: &mut save,
            },
            &mut || {
                setups += 1;
                Ok(startup_outcome())
            },
            &mut |line| logs.push(line.to_owned()),
        )
        .expect("no setup runs");
        assert!(wiring.is_none());
        assert_eq!(setups, 0);
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn explicit_startup_failure_is_fatal_and_logged() {
        let mut env = |_: &str| None;
        let mut scan = || panic!("explicit enable must not scan");
        let mut save = || panic!("explicit enable must not persist");
        let mut logs = Vec::new();
        let error = chrome_startup_wiring(
            ChromeStartupInputs {
                chrome_flag: Some(true),
                non_interactive: true,
                subscriber: true,
                is_ant: false,
                config_default_enabled: None,
                cached_extension_installed: None,
                feature_enabled: false,
                env: &mut env,
                scan: &mut scan,
                save_positive: &mut save,
            },
            &mut || Err("no executable".to_owned()),
            &mut |line| logs.push(line.to_owned()),
        )
        .expect_err("legacy exits 1 when setupClaudeInChrome throws");
        assert_eq!(error, "no executable");
        assert_eq!(logs, vec!["[Claude in Chrome] Error: no executable"]);
    }

    #[test]
    fn auto_startup_failure_fails_open() {
        let mut env = |_: &str| None;
        let mut scan = || true;
        let mut save = || {};
        let mut logs = Vec::new();
        let wiring = chrome_startup_wiring(
            ChromeStartupInputs {
                chrome_flag: None,
                non_interactive: false,
                subscriber: false,
                is_ant: true,
                config_default_enabled: Some(false),
                cached_extension_installed: Some(true),
                feature_enabled: false,
                env: &mut env,
                scan: &mut scan,
                save_positive: &mut save,
            },
            &mut || Err("native host unavailable".to_owned()),
            &mut |line| logs.push(line.to_owned()),
        )
        .expect("auto-enable swallows setup errors");
        assert!(wiring.is_none());
        assert_eq!(
            logs,
            vec!["[Claude in Chrome] Error (auto-enable): native host unavailable"]
        );
    }

    #[test]
    fn startup_setup_runs_once_per_call_and_reuses_the_wrapper() {
        let mut fs = RecordingWrapperFs::default();
        let mut installs = 0;
        let mut setups = 0;
        let mut wrapper_creations = 0;
        let mut env = |_: &str| None;
        let mut scan = || true;
        let mut save = || {};
        let mut logs = Vec::new();
        for _ in 0..2 {
            let wiring = chrome_startup_wiring(
                ChromeStartupInputs {
                    chrome_flag: None,
                    non_interactive: false,
                    subscriber: false,
                    is_ant: true,
                    config_default_enabled: None,
                    cached_extension_installed: Some(true),
                    feature_enabled: false,
                    env: &mut env,
                    scan: &mut scan,
                    save_positive: &mut save,
                },
                &mut || {
                    setups += 1;
                    Ok(setup_claude_in_chrome_with(
                        ChromeSetupOptions {
                            exec_path: &exec(),
                            config_home: &home(),
                            bypass_permissions: false,
                        },
                        &mut fs,
                        &mut |_| {
                            installs += 1;
                            install_outcome(false)
                        },
                        &mut |line| {
                            if line.starts_with("[Claude in Chrome] Created") {
                                wrapper_creations += 1;
                            }
                        },
                    ))
                },
                &mut |line| logs.push(line.to_owned()),
            )
            .expect("injected setup cannot fail")
            .expect("auto-enable wires the session");
            assert_eq!(wiring.mode, ChromeEnableMode::Auto);
        }
        assert_eq!(setups, 2, "one setup per startup invocation");
        assert_eq!(fs.writes.len(), 1, "the wrapper is written once");
        assert_eq!(installs, 2, "legacy always reruns the installer chain");
        assert_eq!(wrapper_creations, 1);
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[test]
    fn chrome_prompt_precedes_the_user_append() {
        assert_eq!(merge_chrome_prompt("chrome", None), "chrome");
        assert_eq!(merge_chrome_prompt("chrome", Some("")), "chrome");
        assert_eq!(
            merge_chrome_prompt("chrome", Some("user")),
            "chrome\n\nuser"
        );
    }
}
