//! r120 / lane tuipty — the assembled TUI, driven through a REAL pseudo-console.
//!
//! Every other TUI test in this tree is a unit test of a state machine. This
//! file is the missing leg: it spawns the shipped `codeness` binary as a CHILD
//! of a Windows pseudo-console (`rust/pty.rs`), and asserts on what actually
//! came back through the console pipes.
//!
//! ## What is provable here, and what is not
//!
//! Two claims are separated deliberately, because this host proves one and
//! refutes the other:
//!
//! * **The harness works.** `rust/pty.rs` creates one pseudo-console, attaches
//!   a child to it, and that child reports a real console on its own stdio.
//!   `pty_attaches_a_real_console_to_the_child` asserts exactly that, using a
//!   child (`cmd.exe`) whose observation does not depend on the relay.
//! * **Child output reaches the parent.** On this machine it does NOT. The
//!   console attaches (`stdout=console 120x30`) and `conhost --headless` runs,
//!   but `PeekNamedPipe` on the console's output pipe reports `avail=0` in
//!   every sample, before and after the child exits, and the same is true of
//!   the tree's pre-existing `tests/pty_run.py` driver unchanged from r100.
//!   `AllocConsole()` fails with ERROR_ACCESS_DENIED (5) in this process.
//!
//! **RESOLVED in r121.** The relay tests above were `#[ignore]`d, and the
//! "host cannot relay" diagnosis was wrong: three Win32 defects in `rust/pty.rs`
//! gave the child its own console instead of the pseudo-console. See
//! `docs/rust-rewrite/TUI_PTY_PROBE.md` for the call-by-call proof and
//! `rust/pty.rs`'s `lpValue` / `EXTENDED_STARTUPINFO_PRESENT` /
//! `STARTF_USESTDHANDLES` notes for the fixes. All three now run unignored:
//! `cargo test --test tui_pty_acceptance` -> 12 passed / 0 failed / 0 ignored.
//!
//! The lesson worth keeping: `AllocConsole()==ERROR_ACCESS_DENIED` means a
//! console is ALREADY attached, not that none is.

#[path = "support/chat_effort_cases.rs"]
mod chat_effort_cases;
#[path = "support/hanging_provider.rs"]
mod hanging_provider;
#[path = "support/live_permission_cases.rs"]
mod live_permission_cases;
use hanging_provider::{HangingProvider, read_http_request};
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[path = "support/pty_lifecycle.rs"]
mod lifecycle;
#[path = "../rust/pty.rs"]
mod pty;

use pty::{PtySession, PtySize};

/// Escaped rendering, so a failure message carries the bytes verbatim.
fn escape(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &byte in bytes {
        match byte {
            0x1b => out.push_str("\\x1b"),
            b'\r' => out.push_str("\\r"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out
}

/// First and last 200 characters of the escaped stream, which is what the lane
/// report has to quote.
/// Reconstruct the visible text from a PTY byte stream.
///
/// Ink emits unstyled spaces as cursor-forward moves (`ESC [ n C`) instead of
/// space bytes, so a raw `contains("two words")` misses every gap. This replays
/// the movement sequences well enough for content assertions: forward moves
/// become spaces, other CSI/OSC sequences are dropped, and CR/LF survive.
fn screen_text(bytes: impl AsRef<[u8]>) -> String {
    let raw = String::from_utf8_lossy(bytes.as_ref());
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                let mut body = String::new();
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        if next == 'C' {
                            let count = body.parse::<usize>().unwrap_or(1).max(1);
                            out.extend(std::iter::repeat_n(' ', count));
                        }
                        break;
                    }
                    body.push(next);
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

#[path = "support/terminal_view.rs"]
mod terminal_view;
use terminal_view::{char_width, screen_view, screen_view_at, screen_view_with_sizes};

#[test]
fn screen_view_keeps_wide_glyphs_contiguous_and_preserves_cursor_columns() {
    let size = PtySize::new(12, 3).unwrap();
    let bytes = "首批\x1b[1;7H正文\x1b[2;1H流式";
    assert_eq!(screen_view_at(bytes.as_bytes(), size), "首批  正文\n流式");
}

#[test]
fn replay_treats_dcs_as_control_data_but_never_hides_a_bare_tmux_prefix() {
    let dcs = "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x07";
    let frame = |s: &str| screen_view_at(s.as_bytes(), PtySize::new(40, 4).unwrap());
    assert_eq!(frame(&format!("a{dcs}\x1b\\b")), "ab");
    assert_eq!(
        frame("a\x1bPtmux;\x1b\x1b]52;c;Zm9v\x1b\x1b\\xx\x1b\\b"),
        "ab"
    );
    assert_eq!(frame(&format!("a{dcs}")), "a");
    assert_eq!(frame(&format!("a{dcs}\x1b[2;1HFind:")), "a\nFind:");
    assert_eq!(frame("tmux;]52;c;Zm9v"), "tmux;]52;c;Zm9v");
}

#[test]
fn resize_replay_keeps_the_old_wrap_and_applies_the_new_clear() {
    let narrow = PtySize::new(8, 4).unwrap();
    let wide = PtySize::new(12, 4).unwrap();
    let mut bytes = b"123456789\r\n".to_vec();
    let wide_at = bytes.len();
    bytes.extend_from_slice("首批".as_bytes());
    let mut sizes = vec![(0, narrow), (wide_at, wide)];
    assert_eq!(screen_view_with_sizes(&bytes, &sizes), "12345678\n9\n首批");
    assert_eq!(screen_view_at(&bytes, wide), "123456789\n首批");

    bytes.extend_from_slice(b"\x1b[2");
    sizes.push((bytes.len(), narrow));
    bytes.extend_from_slice("J\x1b[H新草稿".as_bytes());
    assert_eq!(screen_view_with_sizes(&bytes, &sizes), "新草稿");

    let split_glyph = "1234567宽".as_bytes();
    let sizes = [(0, narrow), (8, wide)];
    assert_eq!(screen_view_with_sizes(&split_glyph[..8], &sizes), "1234567");
    assert_eq!(screen_view_with_sizes(split_glyph, &sizes), "1234567宽");
}

fn sample(bytes: &[u8]) -> String {
    let escaped = escape(bytes);
    let chars: Vec<char> = escaped.chars().collect();
    if chars.len() <= 400 {
        return escaped;
    }
    let head: String = chars[..200].iter().collect();
    let tail: String = chars[chars.len() - 200..].iter().collect();
    format!("{head} … {tail}")
}

fn binary() -> PathBuf {
    match std::env::var_os("CODENESS_PTY_TEST_BINARY") {
        Some(path) => std::fs::canonicalize(path)
            .expect("CODENESS_PTY_TEST_BINARY must be an existing binary"),
        None => PathBuf::from(env!("CARGO_BIN_EXE_codeness")),
    }
}

fn scratch(tag: &str) -> PathBuf {
    thread_local! {
        static RUN: tempfile::TempDir = {
            let root = std::env::var_os("CODENESS_TEST_ROOT").map(PathBuf::from).unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("lane-r120-tuipty")
            });
            std::fs::create_dir_all(&root).expect("create PTY fixture root");
            tempfile::Builder::new().prefix("run-").tempdir_in(root).expect("unique fixture directory")
        };
    }
    RUN.with(|run| {
        let path = run.path().join(tag);
        std::fs::create_dir(&path).expect("each fixture name belongs to one test");
        path
    })
}

#[test]
fn scratch_directories_are_isolated_and_removed_with_their_owner() {
    let make = || {
        std::thread::spawn(|| {
            let path = scratch("same-name");
            std::fs::write(path.join("marker"), b"private").unwrap();
            path
        })
    };
    let (first, second) = (make(), make());
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    assert_ne!(first, second);
    assert!(!first.exists() && !second.exists());
}

/// MSVCRT command-line quoting, so one argv element survives `CreateProcessW`.
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
        } else if ch == '"' {
            out.push_str(&"\\".repeat(slashes * 2 + 1));
            out.push('"');
            slashes = 0;
        } else {
            out.push_str(&"\\".repeat(slashes));
            out.push(ch);
            slashes = 0;
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('"');
    out
}

fn command_line(args: &[&str]) -> String {
    args.iter()
        .map(|arg| quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A credential-free, network-free child environment.
///
/// Every credential variable is REMOVED rather than blanked, so a saved key in
/// the operator's own environment can never be inherited by a test run; the
/// config home and the home directory are both pointed at the scratch dir, so
/// nothing reads the real `~/.codeness`. `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`
/// is the CLI's own switch for the same property.
fn isolated_env(config_home: &Path, home: &Path) -> Option<Vec<u16>> {
    isolated_env_with(config_home, home, &[])
}

/// [`isolated_env`] plus explicit overrides, applied AFTER the credential
/// removals so a fixture can supply its own fake key and loopback endpoint.
/// A duplicate name is dropped from the inherited list rather than appended
/// twice, because `CreateProcessW` resolves duplicates ambiguously.
fn isolated_env_with(config_home: &Path, home: &Path, extra: &[(&str, &str)]) -> Option<Vec<u16>> {
    let mut pairs: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| {
            !key.eq_ignore_ascii_case("TMUX")
                && !key.eq_ignore_ascii_case("STY")
                && !matches!(
                    key.as_str(),
                    "CODENESS_API_KEY"
                        | "CODENESS_CONFIG_DIR"
                        | "CODENESS_API_FORMAT"
                        | "CODENESS_MODEL"
                        | "CODENESS_PROVIDER"
                        | "CODENESS_BASE_URL"
                        | "ANTHROPIC_API_KEY"
                        | "ANTHROPIC_AUTH_TOKEN"
                        | "ANTHROPIC_BASE_URL"
                        | "ANTHROPIC_MODEL"
                        | "CLAUDE_CODE_OAUTH_TOKEN"
                        | "OPENAI_API_KEY"
                        | "DOGE_API_KEY"
                        | "CLAUDE_CONFIG_DIR"
                        | "HOME"
                        | "USERPROFILE"
                        | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
                        | "USER_TYPE"
                        | "CLAUDE_CODE_USE_BEDROCK"
                        | "CLAUDE_CODE_USE_VERTEX"
                        // Token/effort knobs are inherited from the host
                        // shell that runs the suite (a developer's Claude
                        // Code session sets these). Letting them through
                        // silently changes `max_tokens`, the thinking budget
                        // and the requested effort, so a fixture that pins
                        // "8192" or "2048" sees the host's values instead.
                        // A fixture that wants one supplies it in `extra`.
                        | "CLAUDE_CODE_MAX_OUTPUT_TOKENS"
                        | "CLAUDE_CODE_MAX_CONTEXT_TOKENS"
                        | "MAX_THINKING_TOKENS"
                        | "CLAUDE_CODE_EFFORT_LEVEL"
                        | "CLAUDE_EFFORT"
                        | "CLAUDE_CODE_DISABLE_THINKING"
                        | "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING"
                        | "CLAUDE_CODE_EXTRA_BODY"
                        | "CLAUDE_CODE_MODEL_CATALOG"
                        | "CLAUDE_CODE_SUBAGENT_MODEL"
                )
        })
        .collect();
    pairs.push((
        "CODENESS_CONFIG_DIR".into(),
        config_home.to_string_lossy().into_owned(),
    ));
    pairs.push((
        "CLAUDE_CONFIG_DIR".into(),
        config_home.join("legacy").to_string_lossy().into_owned(),
    ));
    pairs.push(("HOME".into(), home.to_string_lossy().into_owned()));
    pairs.push(("USERPROFILE".into(), home.to_string_lossy().into_owned()));
    pairs.push((
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
        "1".into(),
    ));
    for (name, value) in extra {
        pairs.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        pairs.push(((*name).to_owned(), (*value).to_owned()));
    }
    pty::build_env_block(&pairs)
}

/// Run to exit, collecting everything the console relayed.
fn run_to_exit(
    args: &[&str],
    cwd: &Path,
    env_block: Option<&[u16]>,
    timeout: Duration,
) -> (Vec<u8>, u32) {
    let mut session = PtySession::spawn_with_env(
        &command_line(args),
        cwd,
        PtySize::new(120, 30).expect("120x30 is a valid pty size"),
        env_block,
    )
    .expect("a pseudo-console child must spawn");
    session
        .read_until_exit(timeout)
        .expect("a `--help`/`--version` child must exit inside the timeout")
}

// ---------------------------------------------------------------------------
// 1. The harness: a pseudo-console really attaches to the child.
// ---------------------------------------------------------------------------

/// The claim `rust/pty.rs` exists to make good on: one console, one child,
/// attached. `cmd.exe` reports its own console through a file, so this does not
/// depend on the output relay at all — which is what makes it green on a host
/// whose relay is dead while still proving the attach is real.
#[test]
fn pty_attaches_a_real_console_to_the_child() {
    let dir = scratch("attach");
    // Keep the report path relative to the child cwd so `cmd.exe` doesn't have
    // to parse a temporary absolute path containing spaces as a redirect target.
    let report = dir.join("console-report.txt");
    // `mode con` prints the console's line/column count to CONOUT$, which is
    // the console itself, not the relay. Redirecting it to a FILE is what makes
    // the observation independent of the output pipe.
    let command = "cmd.exe /D /S /C \"mode con > console-report.txt\"";
    let mut session = PtySession::spawn(&command, &dir, PtySize::new(120, 30).unwrap())
        .expect("pseudo-console spawn");
    let pid = session.process_id();
    assert_ne!(pid, 0, "a spawned child must report a process id");
    assert_eq!(session.size(), PtySize::new(120, 30).unwrap());
    let _ = session.read_until_exit(Duration::from_secs(20));

    let text = std::fs::read_to_string(&report).unwrap_or_default();
    // `mode con` is LOCALIZED and codepage-dependent: this host's default
    // console codepage 936 writes `行: 120` in GBK, which `read_to_string`
    // cannot decode, so the assertion is on the decoded-lossy form and on the
    // column count rather than on an English label.
    let decoded = String::from_utf8_lossy(&std::fs::read(&report).unwrap_or_default()).into_owned();
    assert!(
        decoded.contains("120") || text.contains("120"),
        "the child's `mode con` must show the pty's 120-column geometry; the \
         console was not attached. raw={:?} decoded={:?}",
        std::fs::read(&report).map(|bytes| escape(&bytes)),
        decoded
    );
    // The console's own mode must be a console mode, not a pipe: a piped
    // stdout has no `mode con` at all.
    assert!(
        !decoded.is_empty() || !text.is_empty(),
        "the child must have been able to query a console at all"
    );
}

/// Resize is a real console operation on a live console: it must succeed before
/// the child exits and be refused afterwards.
#[test]
fn resize_is_rejected_after_the_child_exits() {
    let dir = scratch("resize");
    let mut session = PtySession::spawn(
        "cmd.exe /D /S /C \"ping -n 6 127.0.0.1 > NUL\"",
        &dir,
        PtySize::new(40, 12).unwrap(),
    )
    .expect("pty spawn for resize");
    session
        .resize(PtySize::new(120, 40).unwrap())
        .expect("a resize of a live console must succeed");
    assert_eq!(session.size(), PtySize::new(120, 40).unwrap());
    session
        .resize(PtySize::new(40, 12).unwrap())
        .expect("a second resize must also succeed");
    assert_eq!(session.size(), PtySize::new(40, 12).unwrap());
    let _ = session.read_until_exit(Duration::from_secs(30));
    assert!(
        session.resize(PtySize::new(120, 40).unwrap()).is_err(),
        "resizing an exited session must be refused, not silently succeed"
    );
}

// ---------------------------------------------------------------------------
// 2. The relay: child output arrives through the console pipes.
//    BLOCKED on this host — see the module docs.
// ---------------------------------------------------------------------------

/// `codeness --help` through the pseudo-console: exit code AND bytes.
///
/// The flag is the credential-free entry point by construction — `--help` is
/// answered by clap inside `Options::try_parse_from` (`rust/main.rs`), before
/// `Settings::load` reads any credential — so this makes no network request.
#[test]
fn version_arrives_through_the_console() {
    let cwd = scratch("version-cwd");
    let config = scratch("version-config");
    let env_block = isolated_env(&config, &cwd);
    let (bytes, code) = run_to_exit(
        &[&binary().to_string_lossy(), "--version"],
        &cwd,
        env_block.as_deref(),
        Duration::from_secs(30),
    );
    assert_eq!(code, 0, "`--version` exits 0; captured={}", sample(&bytes));
    assert!(
        !bytes.is_empty(),
        "`--version` must print through the console; captured 0 bytes"
    );
    let text = screen_text(&bytes);
    let version = package_version();
    assert!(
        text.contains(&version) && text.contains("(CodeNess Legacy)"),
        "the version line must arrive (expected {version}); captured={}",
        sample(&bytes)
    );
}

/// `package.json`'s `legacyVersion ?? version` — the same value
/// `bootstrap::legacy_version` embeds. Reading it here (rather than pinning a
/// literal) keeps the fixture honest across a version bump.
fn package_version() -> String {
    let raw = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/package.json"))
        .expect("package.json must be readable");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("package.json must parse");
    value["legacyVersion"]
        .as_str()
        .or_else(|| value["version"].as_str())
        .expect("package.json needs legacyVersion or version")
        .to_owned()
}

/// `codeness --help` through the pseudo-console: exit code AND bytes.
#[test]
fn help_arrives_through_the_console() {
    let cwd = scratch("help-cwd");
    let config = scratch("help-config");
    let env_block = isolated_env(&config, &cwd);
    let (bytes, code) = run_to_exit(
        &[&binary().to_string_lossy(), "--help"],
        &cwd,
        env_block.as_deref(),
        Duration::from_secs(30),
    );
    assert_eq!(code, 0, "`--help` exits 0; captured={}", sample(&bytes));
    assert!(
        !bytes.is_empty(),
        "`--help` must print through the console; captured 0 bytes"
    );
    let text = screen_text(&bytes);
    assert!(
        text.contains("Usage"),
        "the usage block must arrive; captured={}",
        sample(&bytes)
    );
}

#[test]
fn fresh_start_without_api_or_model_opens_the_composer() {
    let cwd = scratch("unconfigured-project");
    let config = scratch("unconfigured-config");
    let home = scratch("unconfigured-home");
    let env = isolated_env(&config, &home);
    let size = PtySize::new(120, 30).unwrap();
    let mut session = PtySession::spawn_with_env(
        &command_line(&[&binary().to_string_lossy()]),
        &cwd,
        size,
        env.as_deref(),
    )
    .expect("launch with an empty configuration");
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "fresh workspace trust dialog", |view| {
        view.contains("I trust this folder")
    });
    session.write_input(b"\r").unwrap();
    let composer = capture.wait(&mut session, "unconfigured composer", |view| {
        composer_row(view, '❯', "")
    });
    assert!(
        composer.contains("No credential configured") && composer.contains("/login"),
        "the first screen must name the credential fix; {composer}"
    );
    assert!(
        !composer.contains("Let's get started."),
        "a credential-free launch must not mount the onboarding wizard; {composer}"
    );
    let config_after_start =
        std::fs::read_to_string(config.join("config.json")).expect("startup config");
    assert!(
        !config_after_start.contains("hasCompletedOnboarding"),
        "a credential-free launch must not claim onboarding is complete: {config_after_start}"
    );
    session.write_input(b"hi\r").unwrap();
    let login_hint = "Not logged in · Please run /login";
    capture.wait(&mut session, "turn-local credential prompt", |view| {
        view.contains(login_hint) && composer_row(view, '❯', "")
    });
    session.write_input(b"x").unwrap();
    let idle = capture.wait(&mut session, "editable unconfigured composer", |view| {
        composer_row(view, '❯', "x")
    });
    assert_eq!(idle.matches(login_hint).count(), 1, "{idle}");
    session.write_input(b"\x7f").unwrap();
    capture.wait(&mut session, "draft cleared", |view| {
        composer_row(view, '❯', "")
    });
    let (_, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0);
}

#[test]
fn skills_dialog_pages_and_keeps_its_tail_after_resize_and_arrow_keys() {
    fn top_row(view: &str) -> Option<usize> {
        let range = view.lines().rev().find(|line| line.contains("PgUp/PgDn"))?;
        range.trim().split_once('–')?.0.parse().ok()
    }

    let (cwd, config) = trusted_tui_scratch("skills-viewport");
    std::fs::create_dir(cwd.join(".git")).unwrap();
    let skills = cwd.join(".codeness/skills");
    for index in 0..36 {
        let path = skills.join(format!("skill-{index:02}"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("SKILL.md"),
            format!("---\nname: skill-{index:02}\ndescription: viewport\n---\nbody"),
        )
        .unwrap();
    }
    let size = PtySize::new(80, 14).unwrap();
    let mut session = spawn_tui_at(&cwd, &config, &config, &[], &[], size);
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "skills composer", |view| {
        composer_row(view, '❯', "")
    });
    session.write_input(b"/skills\r").unwrap();
    let first = capture.wait(&mut session, "first skills page", |view| {
        view.contains("skill-00") && view.contains("Esc to close") && top_row(view).is_some()
    });
    assert!(!first.contains("skill-35"), "{first}");
    let start = top_row(&first).unwrap();
    session.write_input(b"\x1b[6~").unwrap();
    let page = capture.wait(&mut session, "skills page down", |view| {
        top_row(view).is_some_and(|row| row > start + 1)
    });
    assert!(page.contains("Esc to close"), "{page}");
    let paged = top_row(&page).unwrap();
    session.write_input(b"\x1b[B").unwrap();
    let arrow = capture.wait(&mut session, "skills arrow keeps page", |view| {
        top_row(view) == Some(paged + 1)
    });
    assert!(arrow.contains("Esc to close"), "{arrow}");
    capture.resize(&mut session, PtySize::new(32, 12).unwrap());
    let narrow = capture.wait(&mut session, "skills narrow page", |view| {
        top_row(view) == Some(paged + 1) && view.contains("Esc to close")
    });
    assert!(!narrow.contains("skill-00"), "{narrow}");
    session.write_input(b"\x1b[F").unwrap();
    let last = capture.wait(&mut session, "end of skills list", |view| {
        view.contains("skill-35") && top_row(view).is_some_and(|row| row > paged + 1)
    });
    let last_row = top_row(&last).unwrap();
    session.write_input(b"\r\x1b[A").unwrap();
    capture.wait(
        &mut session,
        "enter leaves the skill list read-only",
        |view| top_row(view) == Some(last_row - 1) && view.contains("Esc to close"),
    );
    session.write_input(b"\x1b[5~").unwrap();
    capture.wait(&mut session, "skills page up", |view| {
        top_row(view).is_some_and(|row| row < last_row - 2)
    });
    session.write_input(b"\x1b[H").unwrap();
    capture.wait(&mut session, "home of skills list", |view| {
        top_row(view) == Some(start) && view.contains("skill-00")
    });
    capture.resize(&mut session, size);
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "close skills and resume editing", |view| {
        composer_row(view, '❯', "") && !view.contains("Esc to close")
    });
    let (_, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0);
}

// ---------------------------------------------------------------------------
// 4. The interactive interrupt: a real Ctrl+C ends a running turn.
//
// The turn handler runs on the TUI's main thread, which is parked in it for
// the whole turn, so the busy-keyboard pump (`rust/tty/busy_turn.rs`) is the
// only reader. This leg proves the assembled binary, not the state machine:
// a custom slash command expands to `Action::Prompt` (the gate this lane
// widened from plain prompts), the provider is held open, the console sends
// 0x03, and the turn must unwind and hand the prompt back.
// ---------------------------------------------------------------------------

/// Text a custom slash command carries into the provider request, so the mock
/// can tell a foreground turn from any incidental request.
const TURN_MARKER: &str = "LANE_R126_SLOW_TURN";

/// A REAL Ctrl+C through a REAL console ends a running `/slow` turn.
///
/// This is the end-to-end claim the lane exists for:
///
/// 1. The test waits for the ready footer, types `/slo`, and proves `/slow` plus
///    its fixture description is present in typeahead before submitting. `/slow`
///    is a custom command, so `slash::dispatch` answers
///    `Action::Prompt(body)` and `main.rs` runs it through `ask()` →
///    `ask_with_cancel`, which registers the provider token. The pump gate
///    must therefore arm for a *slash* turn, not only `Action::NotSlash`.
/// 2. The provider fully reads the request and holds only a body containing
///    `TURN_MARKER`; incidental/partial connections are closed and cannot consume
///    the fixture. The request signal is the synchronization point — no sleep
///    guesses at startup.
/// 3. `0x03` on the console input pipe reaches the pump's reader, which calls
///    `cancel_registered_turn()`. The token's `check()` boundary returns the
///    turn and the prompt displays `Request cancelled by user` without a second error.
/// 4. The first post-turn Ctrl+C clears nothing (the input is empty) and arms
///    the exit hint; the second inside `DOUBLE_PRESS_TIMEOUT_MS` exits 0.
///
/// Without the pump the handler never returns (the provider is deliberately
/// silent), so neither the cancellation notice nor the idle exit hint can arrive.
#[test]
fn ctrl_c_interrupts_a_running_slash_prompt_turn() {
    let cwd = scratch("interrupt-cwd");
    let config = scratch("interrupt-config");
    let commands = cwd.join(".claude").join("commands");
    const SLOW_DESCRIPTION: &str = "Loopback cancellation fixture";
    std::fs::create_dir_all(&commands).expect("custom-command directory");
    std::fs::write(
        commands.join("slow.md"),
        format!("---\ndescription: {SLOW_DESCRIPTION}\n---\nRun the slow prompt {TURN_MARKER}.\n"),
    )
    .expect("custom slash command written");

    // Trust is keyed by the GIT ROOT when the cwd is inside a repository
    // (`rust/config.rs:5989`). The scratch dir lives under this crate's
    // `target/`, so the worktree root is the key. The config home is isolated,
    // so trusting that one path in this child grants nothing to the operator.
    let key = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_owned()
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut projects = serde_json::Map::new();
    for path in [manifest, cwd.as_path()] {
        projects.insert(
            key(path),
            serde_json::json!({"hasTrustDialogAccepted": true}),
        );
    }
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({"projects": projects}).to_string(),
    )
    .expect("trust config written");

    let home = scratch("interrupt-home");
    let provider = HangingProvider::start(TURN_MARKER);
    let env_block = isolated_env_with(
        &config,
        &home,
        &[
            // A local fake credential, never a real key: the only endpoint it
            // can authorise is the explicit loopback URL below.
            ("CODENESS_API_KEY", "sk-ant-fake-lane-r126"),
            ("ANTHROPIC_BASE_URL", provider.address.as_str()),
            ("CODENESS_MAX_RETRIES", "0"),
        ],
    );
    let binary = binary();
    let binary_arg = binary.to_string_lossy();
    let command = command_line(&[
        binary_arg.as_ref(),
        "--model",
        "claude-opus-5",
        "--api-format",
        "anthropic",
        "--base-url",
        provider.address.as_str(),
    ]);
    let mut session = PtySession::spawn_with_env(
        &command,
        &cwd,
        PtySize::new(120, 30).expect("120x30 is a valid pty size"),
        env_block.as_deref(),
    )
    .expect("a pseudo-console child must spawn");
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_view(bytes).contains(PROMPT_FOOTER) }
        ),
        "TUI never reached its ready prompt; screen:\n{}",
        screen_view(&relayed)
    );
    session
        .write_input(b"/slo")
        .expect("type custom slash prefix");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(20),
            |bytes| {
                screen_view(bytes)
                    .lines()
                    .any(|line| line.contains("/slow") && line.contains(SLOW_DESCRIPTION))
            }
        ),
        "/slow was not present in the command typeahead; screen:\n{}",
        screen_view(&relayed)
    );
    session
        .write_input(b"w\r")
        .expect("submit confirmed /slow command");
    assert!(
        pump_until(&mut session, &mut relayed, Duration::from_secs(90), |_| {
            provider.received_turn()
        }),
        "the /slow marked turn never reached the provider; screen:\n{}",
        screen_view(&relayed)
    );

    // The token is registered before this request is sent
    // (`ask_with_cancel`), and the pump was installed before the handler, so
    // the turn is interruptible the moment the mock sees it.
    session.write_input(b"\x03").expect("send Ctrl+C");
    let mut bytes = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut bytes,
            Duration::from_secs(15),
            |output| { screen_text(output).contains("Request cancelled by user") }
        ),
        "cancel never returned to the prompt: {}",
        sample(&bytes)
    );
    session.write_input(b"\x03").expect("arm the exit hint");
    assert!(
        pump_until(&mut session, &mut bytes, Duration::from_secs(2), |output| {
            screen_text(output).contains("Press Ctrl-C again to exit")
        }),
        "the prompt did not handle the first idle Ctrl+C: {}",
        sample(&bytes)
    );
    session.write_input(b"\x03").expect("second Ctrl+C exits");

    let (tail, code) = session
        .read_until_exit(Duration::from_secs(15))
        .expect("the TUI must return to the prompt and exit after the cancel");
    bytes.extend_from_slice(&tail);
    let text = screen_text(&bytes);
    assert_eq!(
        code,
        0,
        "a cancelled turn must end at the prompt, not exit the process; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Request cancelled by user"),
        "the post-handler fold never printed the cancel notice; relayed={}",
        sample(&bytes)
    );
    assert!(
        !text.contains("Request failed:") && !text.contains("provider request cancelled"),
        "keyboard cancellation should not also print a failure; relayed={}",
        sample(&bytes)
    );
}

/// 5. `/resume` mounts the LogSelector core as a real TUI overlay.
///
/// The fixture writes a Rust-native session JSON into the isolated config
/// home's `data/sessions/` — the store `SessionLocator` reads — so the
/// assertion covers the production path from slash dispatch through
/// `entries_from_session_summaries` to the painted frame, then Enter
/// through `Action::Resume(Some(id))` and back to the status line. The
/// child never contacts a provider: no turn is submitted.
#[test]
fn resume_picker_mounts_over_the_real_session_store() {
    let cwd = scratch("resume-picker-cwd");
    let config = scratch("resume-picker-config");

    // Trust the scratch cwd the same way the interrupt test does; without it
    // the child stops at the trust dialog before it ever reads a slash line.
    let key = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_owned()
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut projects = serde_json::Map::new();
    for path in [manifest, cwd.as_path()] {
        projects.insert(
            key(path),
            serde_json::json!({"hasTrustDialogAccepted": true}),
        );
    }
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({"projects": projects}).to_string(),
    )
    .expect("trust config written");

    let session_id = "11111111-1111-1111-1111-111111111111";
    let sessions = config.join("data").join("sessions");
    std::fs::create_dir_all(&sessions).expect("session store directory");
    std::fs::write(
        sessions.join(format!("{session_id}.json")),
        serde_json::json!({
            "version": 2,
            "id": session_id,
            "name": "r129 picker session",
            "created_at": 1_700_000_000_000u64,
            "updated_at": 1_700_000_100_000u64,
            "messages": [
                {"role": "user", "content": "first live prompt"},
                {"role": "assistant", "content": "first live answer"}
            ],
            "metadata": {"cwd": cwd.to_string_lossy(), "tag": "infra"}
        })
        .to_string(),
    )
    .expect("session JSON written");

    // A local fake credential, never a real key: no request is made, but the
    // startup credential gate runs before the TUI opens.
    let env_block = isolated_env_with(
        &config,
        &cwd,
        &[
            ("CODENESS_API_KEY", "sk-ant-fake-lane-r129"),
            ("CODENESS_MAX_RETRIES", "0"),
        ],
    );
    let binary = binary();
    let binary_arg = binary.to_string_lossy();
    let command = command_line(&[
        binary_arg.as_ref(),
        "--model",
        "claude-opus-5",
        "--api-format",
        "anthropic",
    ]);
    let mut session = PtySession::spawn_with_env(
        &command,
        &cwd,
        PtySize::new(120, 30).expect("120x30 is a valid pty size"),
        env_block.as_deref(),
    )
    .expect("a pseudo-console child must spawn");

    let mut relayed: Vec<u8> = Vec::new();
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    // Wait for the row, not a fixed sleep: the picker frame is repainted by a
    // loaded host's idle loop, and this case failed once in the r148 gate.
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains("r129 picker session") }
        ),
        "the /resume picker row never painted; relayed={}",
        sample(&relayed)
    );
    // Enter chooses the focused row. That is the full production chain:
    // picker → `InteractiveOutcome::ResumeSession` →
    // `Action::Resume(Some(id))` → `SessionLocator::load`. The loop's
    // status line then carries the resumed id.
    session.write_input(b"\r").expect("select the session row");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(15),
            |bytes| { screen_text(bytes).contains("Resumed session 11111111") }
        ),
        "the resume handler never reported the resumed id; relayed={}",
        sample(&relayed)
    );
    session.write_input(b"\x03").expect("arm the exit hint");
    thread::sleep(Duration::from_millis(150));
    session.write_input(b"\x03").expect("second Ctrl+C exits");

    let (bytes, code) = session
        .read_until_exit(Duration::from_secs(60))
        .expect("the picker must close and the TUI exit");
    let mut all = relayed.clone();
    all.extend_from_slice(&bytes);
    let text = screen_text(&all);
    assert_eq!(code, 0, "relayed={}", sample(&all));
    assert!(
        text.contains("Resume Session"),
        "the /resume picker frame never painted; relayed={}",
        sample(&all)
    );
    assert!(
        text.contains("r129 picker session"),
        "the picker did not render the session store row; relayed={}",
        sample(&all)
    );
    assert!(
        text.contains("Resumed session 11111111"),
        "selecting the row never reached the existing Action::Resume handler; \
         relayed={}",
        sample(&bytes)
    );
}

/// 6. `/resume`'s Ctrl+R rename writes the session's custom title.
///
/// The same isolated store as test 5: Ctrl+R opens the rename view, typed
/// text becomes the new title, and Enter goes through
/// `InteractiveRequest::RenameSession` → `SessionLocator::load` +
/// `save`. The assertion reads the session JSON back, so it proves the
/// persisted result rather than only the painted frame.
#[test]
fn resume_picker_rename_persists_the_custom_title() {
    let cwd = scratch("resume-rename-cwd");
    let config = scratch("resume-rename-config");

    let key = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_owned()
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut projects = serde_json::Map::new();
    for path in [manifest, cwd.as_path()] {
        projects.insert(
            key(path),
            serde_json::json!({"hasTrustDialogAccepted": true}),
        );
    }
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({"projects": projects}).to_string(),
    )
    .expect("trust config written");

    let session_id = "22222222-2222-2222-2222-222222222222";
    let sessions = config.join("data").join("sessions");
    std::fs::create_dir_all(&sessions).expect("session store directory");
    let session_path = sessions.join(format!("{session_id}.json"));
    std::fs::write(
        &session_path,
        serde_json::json!({
            "version": 2,
            "id": session_id,
            "name": "before rename",
            "created_at": 1_700_000_000_000u64,
            "updated_at": 1_700_000_100_000u64,
            "messages": [
                {"role": "user", "content": "first live prompt"},
                {"role": "assistant", "content": "first live answer"}
            ],
            "metadata": {"cwd": cwd.to_string_lossy()}
        })
        .to_string(),
    )
    .expect("session JSON written");

    let env_block = isolated_env_with(
        &config,
        &cwd,
        &[
            ("CODENESS_API_KEY", "sk-ant-fake-lane-r130"),
            ("CODENESS_MAX_RETRIES", "0"),
        ],
    );
    let binary = binary();
    let binary_arg = binary.to_string_lossy();
    let command = command_line(&[
        binary_arg.as_ref(),
        "--model",
        "claude-opus-5",
        "--api-format",
        "anthropic",
    ]);
    let mut session = PtySession::spawn_with_env(
        &command,
        &cwd,
        PtySize::new(120, 30).expect("120x30 is a valid pty size"),
        env_block.as_deref(),
    )
    .expect("a pseudo-console child must spawn");

    let mut relayed: Vec<u8> = Vec::new();
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    // The picker only exists once it has painted; a fixed sleep is a race on a
    // loaded host (this case failed once in the r148 gate and passed alone).
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PICKER_TITLE) }
        ),
        "the resume picker never painted; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"\x12")
        .expect("Ctrl+R opens the rename view");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(15),
            |bytes| { screen_view(bytes).contains("Rename session:") }
        ),
        "Ctrl+R never opened the rename view; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"renamed by pty")
        .expect("type the new title");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(15),
            |bytes| { screen_view(bytes).contains("renamed by pty") }
        ),
        "the rename view never echoed the typed title; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"\r")
        .expect("Enter saves the new title");
    // The save closes the rename view and repaints the picker with the new
    // title; the second Enter must not land in the rename input.
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(15),
            |bytes| {
                let view = screen_view(bytes);
                view.contains(PICKER_TITLE)
                    && view.contains("renamed by pty")
                    && !view.contains("Rename session:")
            }
        ),
        "the picker never repainted after the rename save; relayed={}",
        sample(&relayed)
    );
    // The renamed row is still focused; Enter resumes it and closes the
    // picker, which also proves the rename refreshed the list in place.
    session
        .write_input(b"\r")
        .expect("Enter resumes the renamed row");
    thread::sleep(Duration::from_secs(2));
    session.write_input(b"\x03").expect("arm the exit hint");
    thread::sleep(Duration::from_millis(150));
    session.write_input(b"\x03").expect("second Ctrl+C exits");

    let (bytes, code) = session
        .read_until_exit(Duration::from_secs(60))
        .expect("the picker must close and the TUI exit");
    relayed.extend_from_slice(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&relayed));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap())
            .expect("the session JSON stays valid");
    assert_eq!(
        saved.get("name").and_then(|name| name.as_str()),
        Some("renamed by pty"),
        "the host did not persist the custom title; session={saved}"
    );
}

// ---------------------------------------------------------------------------
// 7. The workspace-trust gate: the dialog answers BEFORE MCP children spawn.
//
// Legacy answers the dialog in `showSetupScreens` (`src/main.tsx:2247`) and
// only then reaches `prefetchAllMcpResources` (`:2417`, "this is where
// execution happens"). The shipped binary must do the same: a user-scope MCP
// server from the isolated config home writes a marker when (and only when) it
// is spawned, so an absent marker in a refused run proves the gate suppressed
// the subsystem, not merely a flag.
// ---------------------------------------------------------------------------

/// The isolated config home's user-scope MCP declaration (`~/.codeness/mcp.json`,
/// `mcp::startup_user_mcp_config_files`) plus, for the trusted leg, the project
/// key the dialog writes. `marker` is written by the server's own command.
fn trust_gate_fixture(tag: &str, trusted: bool) -> (PathBuf, PathBuf, PathBuf) {
    let cwd = scratch(&format!("{tag}-cwd"));
    let config = scratch(&format!("{tag}-config"));
    let marker = cwd.join("mcp-spawned.txt");

    // Trust is persisted under the git-root key (`project_path_for_config`),
    // and the ancestor walk is the second term. Seed both the manifest root and
    // the scratch cwd the way the interrupt fixture does.
    if trusted {
        let key = |path: &Path| {
            path.to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_owned()
        };
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut projects = serde_json::Map::new();
        for path in [manifest, cwd.as_path()] {
            projects.insert(
                key(path),
                serde_json::json!({"hasTrustDialogAccepted": true}),
            );
        }
        std::fs::write(
            config.join("config.json"),
            serde_json::json!({"projects": projects}).to_string(),
        )
        .expect("trust config written");
    }

    std::fs::write(
        config.join("mcp.json"),
        serde_json::json!({"mcpServers": {"trust-gate-probe": {
            "command": "python",
            "args": trust_probe_args(&marker)
        }}})
        .to_string(),
    )
    .expect("user-scope MCP declaration written");

    (cwd, config, marker)
}

fn trust_probe_args(marker: &Path) -> [String; 4] {
    [
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/mcp_stdio_fixture.py")
            .to_string_lossy()
            .into_owned(),
        "trust_gate".into(),
        "trust-gate-probe".into(),
        marker.to_string_lossy().into_owned(),
    ]
}

#[cfg(windows)]
#[test]
fn trust_marker_probe_handles_a_spaced_absolute_path() {
    let dir = scratch("trust marker probe with spaces");
    let marker = dir.join("marker.txt");
    use std::process::{Command, Stdio};

    let mut child = Command::new("python")
        .args(trust_probe_args(&marker))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the local MCP fixture");
    let initialize = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                   "clientInfo": {"name": "trust-test", "version": "1"}}
    });
    writeln!(child.stdin.take().unwrap(), "{initialize}").unwrap();
    let output = child.wait_with_output().expect("fixture exits on EOF");
    assert!(output.status.success(), "{}", sample(&output.stderr));
    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("one JSON-RPC reply");
    assert_eq!(response["id"], initialize["id"]);
    assert_eq!(response["result"]["protocolVersion"], "2025-03-26");
    let trace = std::fs::read_to_string(marker).unwrap();
    let events: Vec<serde_json::Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        events,
        [serde_json::json!({"event": "spawned"}), initialize]
    );
}

/// Spawn the shipped binary in a real console with the isolated fixture env.
fn spawn_trust_gate_child(cwd: &Path, config: &Path, size: PtySize) -> PtySession {
    // A local fake credential, never a real key: no request is sent, but the
    // startup credential gate inside `Settings::load` runs before the dialog.
    let env_block = isolated_env_with(
        config,
        cwd,
        &[("CODENESS_API_KEY", "sk-ant-fake-lane-r132")],
    );
    let binary = binary();
    let binary_arg = binary.to_string_lossy();
    let command = command_line(&[
        binary_arg.as_ref(),
        "--model",
        "claude-opus-5",
        "--api-format",
        "anthropic",
    ]);
    PtySession::spawn_with_env(&command, cwd, size, env_block.as_deref())
        .expect("a pseudo-console child must spawn")
}

/// Esc — legacy's `confirm:no` binding — exits 0 (`TrustDialog.tsx:198`) and
/// must leave the configured MCP server unspawned.
#[test]
fn esc_at_the_untrusted_dialog_never_spawns_the_configured_mcp_server() {
    let (cwd, config, marker) = trust_gate_fixture("trust-gate-esc", false);
    let mut session = spawn_trust_gate_child(&cwd, &config, PtySize::default_size());
    // Let the first full frame reach the console before answering; the dialog
    // erases its rows on the way out, and answering inside the first paint can
    // leave only the title in the relayed stream.
    thread::sleep(Duration::from_millis(500));
    session
        .write_input(b"\x1b")
        .expect("answer the trust dialog with Esc");
    let (bytes, code) = session
        .read_until_exit(Duration::from_secs(60))
        .expect("the untrusted child must answer the dialog and exit");
    let text = screen_text(&bytes);
    assert_eq!(
        code,
        0,
        "Esc is legacy's gracefulShutdownSync(0) path; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Accessing workspace:"),
        "the dialog never painted; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Yes, I trust this folder"),
        "the dialog did not render its choices; relayed={}",
        sample(&bytes)
    );
    assert!(
        !marker.exists(),
        "an MCP server was spawned before workspace trust was answered: {}",
        marker.display()
    );
}

/// "No, exit" is a different exit from Esc; the Ctrl-C-twice path exercises the
/// same `gracefulShutdownSync(1)` arm and must suppress the server too.
#[test]
fn ctrl_c_at_the_untrusted_dialog_exits_one_and_never_spawns_mcp() {
    let (cwd, config, marker) = trust_gate_fixture("trust-gate-ctrl-c", false);
    let mut session = spawn_trust_gate_child(&cwd, &config, PtySize::default_size());
    thread::sleep(Duration::from_millis(500));
    session
        .write_input(b"\x03")
        .expect("arm the dialog's Ctrl-C exit");
    thread::sleep(Duration::from_millis(400));
    session
        .write_input(b"\x03")
        .expect("second Ctrl-C answers the dialog");
    let (bytes, code) = session
        .read_until_exit(Duration::from_secs(60))
        .expect("the refused child must exit");
    assert_eq!(
        code,
        1,
        "Ctrl-C twice is legacy's gracefulShutdownSync(1) path; relayed={}",
        sample(&bytes)
    );
    assert!(
        !marker.exists(),
        "an MCP server was spawned before the refusal: {}",
        marker.display()
    );
}

#[test]
fn responsive_trust_dialog_keeps_the_focused_choice_readable() {
    let (cwd, config, marker) = trust_gate_fixture("short-trust-dialog", false);
    let size = PtySize::new(22, 4).unwrap();
    let mut session = spawn_trust_gate_child(&cwd, &config, size);
    let mut relayed = Vec::new();

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| {
                let screen = screen_view_at(bytes, size);
                let rows = screen.lines().map(str::trim).collect::<Vec<_>>();
                rows.windows(2)
                    .any(|rows| rows == ["❯ Yes, I trust this", "folder"])
            }
        ),
        "the focused trust choice was not readable: {}",
        screen_view_at(&relayed, size)
    );

    session.write_input(b"\x1b[B").expect("focus No, exit");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(10),
            |bytes| {
                screen_view_at(bytes, size)
                    .lines()
                    .any(|row| row.trim() == "❯ No, exit")
            }
        ),
        "the refusal was not focused: {}",
        screen_view_at(&relayed, size)
    );

    session
        .write_input(b"\r")
        .expect("confirm the visible refusal");
    let (bytes, code) = wait_for_exit(&mut session, relayed, "trust refusal");
    assert_eq!(code, 1, "relayed={}", sample(&bytes));
    assert!(
        !marker.exists(),
        "the configured MCP fixture started before trust"
    );
}

/// POSITIVE CONTROL: the same fixture, with the project key already accepted,
/// must reach `ToolRegistry::open` without a dialog and spawn the server. Without
/// this leg the absence assertion above could pass because the fixture never
/// spawns anything at all.
#[test]
fn a_trusted_workspace_skips_the_dialog_and_spawns_the_mcp_server() {
    let (cwd, config, marker) = trust_gate_fixture("trust-gate-accepted", true);
    let mut session = spawn_trust_gate_child(&cwd, &config, PtySize::default_size());

    let mut capture = ResizeCapture::new(PtySize::default_size());
    capture.wait(
        &mut session,
        "trusted workspace reaches the composer",
        |view| view.contains(PROMPT_FOOTER),
    );
    let (bytes, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
    let trace = std::fs::read_to_string(marker).expect("MCP fixture started");
    let events: Vec<serde_json::Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).expect("fixture trace is JSONL"))
        .collect();
    assert_eq!(
        events.first(),
        Some(&serde_json::json!({"event": "spawned"}))
    );
    let methods: Vec<_> = events
        .iter()
        .filter_map(|event| event["method"].as_str())
        .collect();
    assert_eq!(methods.first(), Some(&"initialize"), "{methods:?}");
    assert!(
        methods.contains(&"notifications/initialized"),
        "{methods:?}"
    );
    let text = screen_text(&bytes);
    assert!(
        !text.contains("Accessing workspace:"),
        "an already-trusted workspace must not be prompted again; relayed={}",
        sample(&bytes)
    );
}

// ---------------------------------------------------------------------------
// 8. The remaining §4 interaction rows: session selection movement, the
// `/rewind` MessageSelector, `/agents`, `/tasks`, `/thinkback-play`, and the
// `ctrl+T` TaskListV2 panel.
//
// The helpers below are the same fixture shape tests 5-7 use: a scratch cwd
// trusted in the isolated config home, a Rust-native session JSON in the store
// `SessionLocator` reads, and a real pseudo-console child. Provider traffic is
// never reached, so a local fake credential is the whole of the auth fixture.
// ---------------------------------------------------------------------------

/// A scratch cwd plus a config home whose `config.json` already trusts it (and
/// the manifest root the child starts from). Without the trust entry the child
/// stops at the workspace dialog before reading a slash line.
fn trusted_tui_scratch(tag: &str) -> (PathBuf, PathBuf) {
    let cwd = scratch(&format!("{tag}-cwd"));
    let config = scratch(&format!("{tag}-config"));
    let key = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_owned()
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut projects = serde_json::Map::new();
    for path in [manifest, cwd.as_path()] {
        projects.insert(
            key(path),
            serde_json::json!({"hasTrustDialogAccepted": true}),
        );
    }
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({"projects": projects}).to_string(),
    )
    .expect("trust config written");
    (cwd, config)
}

/// Write one Rust-native session into `<config>/data/sessions`, the store
/// `SessionLocator` lists and loads.
fn seed_native_session(
    config: &Path,
    cwd: &Path,
    id: &str,
    name: &str,
    branch: Option<&str>,
    created_at: u64,
    updated_at: u64,
    messages: serde_json::Value,
) -> PathBuf {
    let sessions = config.join("data").join("sessions");
    std::fs::create_dir_all(&sessions).expect("session store directory");
    let path = sessions.join(format!("{id}.json"));
    let mut metadata = serde_json::json!({"cwd": cwd.to_string_lossy()});
    if let Some(branch) = branch {
        metadata["git_branch"] = serde_json::json!(branch);
    }
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 2,
            "id": id,
            "name": name,
            "created_at": created_at,
            "updated_at": updated_at,
            "messages": messages,
            "metadata": metadata,
        })
        .to_string(),
    )
    .expect("session JSON written");
    path
}

/// The legacy project directory the child's walker computes for `cwd`:
/// `<config>/legacy/projects/<sanitizePath(realpath(cwd))>`.
///
/// Mirrors `canonicalizePath` (realpath plus the Windows verbatim prefix
/// stripped) and `sanitizePath` (every non-alphanumeric becomes `-`) for the
/// scratch paths used here, which are well under the truncation length.
fn legacy_project_dir(config: &Path, cwd: &Path) -> PathBuf {
    let canonical = cwd.canonicalize().expect("the scratch cwd canonicalizes");
    let text = canonical.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let sanitized: String = text
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    config.join("legacy").join("projects").join(sanitized)
}

/// Write a legacy JSONL transcript the walker lists and the importer accepts.
fn seed_legacy_transcript(
    config: &Path,
    cwd: &Path,
    id: &str,
    prompt: &str,
    answer: &str,
) -> PathBuf {
    let project_dir = legacy_project_dir(config, cwd);
    std::fs::create_dir_all(&project_dir).expect("legacy project directory");
    let path = project_dir.join(format!("{id}.jsonl"));
    let lines = [
        serde_json::json!({
            "type": "user",
            "uuid": "pty-legacy-user",
            "parentUuid": null,
            "sessionId": id,
            "timestamp": "2026-01-02T03:04:05.000Z",
            "cwd": cwd.to_string_lossy(),
            "gitBranch": "r150-picker",
            "message": {"role": "user", "content": prompt}
        }),
        serde_json::json!({
            "type": "assistant",
            "uuid": "pty-legacy-assistant",
            "parentUuid": "pty-legacy-user",
            "sessionId": id,
            "timestamp": "2026-01-02T03:04:06.000Z",
            "cwd": cwd.to_string_lossy(),
            "gitBranch": "r150-picker",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": answer}]
            }
        }),
    ];
    let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, body).expect("legacy transcript written");
    path
}

/// Spawn the shipped binary inside the isolated fixture environment.
fn spawn_tui(
    cwd: &Path,
    config: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> PtySession {
    spawn_tui_with_home(cwd, cwd, config, extra_args, extra_env)
}

/// [`spawn_tui`] with the child's `HOME`/`USERPROFILE` named separately.
///
/// The Markdown loader stops its project walk *before* home
/// (`markdownConfigLoader.ts:281`), so a fixture that needs a project ancestor
/// must put home beside the workspace instead of at its cwd.
fn spawn_tui_with_home(
    cwd: &Path,
    home: &Path,
    config: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
) -> PtySession {
    spawn_tui_at(
        cwd,
        home,
        config,
        extra_args,
        extra_env,
        PtySize::default_size(),
    )
}

fn spawn_tui_at(
    cwd: &Path,
    home: &Path,
    config: &Path,
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
    size: PtySize,
) -> PtySession {
    let mut overrides = vec![
        ("CODENESS_API_KEY", "sk-ant-fake-lane-r136"),
        ("CODENESS_MAX_RETRIES", "0"),
    ];
    overrides.extend_from_slice(extra_env);
    let env_block = isolated_env_with(config, home, &overrides);
    let binary = binary();
    let binary_arg = binary.to_string_lossy();
    let mut args = vec![
        binary_arg.as_ref(),
        "--model",
        "claude-opus-5",
        "--api-format",
        "anthropic",
    ];
    args.extend_from_slice(extra_args);
    let command = command_line(&args);
    PtySession::spawn_with_env(&command, cwd, size, env_block.as_deref())
        .expect("a pseudo-console child must spawn")
}

/// Drain the console for `duration` while the TUI keeps painting. Without
/// this the child's output pipe fills during the fixed sleeps, the child
/// blocks on its next write, and queued keys are not processed until the test
/// starts reading at the very end.
fn pump(session: &mut PtySession, collected: &mut Vec<u8>, duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut buffer = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match session.output_available() {
            Some(0) => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Some(_) => {}
            None => return,
        }
        match session.read_output(&mut buffer) {
            Ok(0) => thread::sleep(Duration::from_millis(20)),
            Ok(n) => collected.extend_from_slice(&buffer[..n]),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// [`pump`] until `matches` sees the stream, or `timeout` elapses. The
/// suggestion footer is repainted by the TUI loop, so a fixed sleep is a race
/// on a loaded host; this waits for the byte the assertion is about.
fn pump_until(
    session: &mut PtySession,
    collected: &mut Vec<u8>,
    timeout: Duration,
    mut matches: impl FnMut(&[u8]) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 8192];
    loop {
        if matches(collected) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        match session.output_available() {
            Some(0) => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Some(_) => {}
            None => return false,
        }
        match session.read_output(&mut buffer) {
            Ok(0) => thread::sleep(Duration::from_millis(20)),
            Ok(n) => collected.extend_from_slice(&buffer[..n]),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

struct ResizeCapture {
    bytes: Vec<u8>,
    sizes: Vec<(usize, PtySize)>,
}

// Wide reading views put the range after the conversation title; compact views
// start with the range itself. Parse that one header, never a body occurrence.
fn transcript_range(row: &str) -> Option<(usize, usize, usize)> {
    let row = row.trim_start();
    let row = if let Some(titled) = row.strip_prefix("Conversation") {
        titled.trim_start().strip_prefix('·')?.trim_start()
    } else {
        row
    };
    let range = row.strip_prefix("rows ")?;
    let range = range.strip_suffix(" (all)").unwrap_or(range);
    let (bounds, total) = range.split_once(" of ").or_else(|| range.split_once('/'))?;
    let (from, to) = bounds.split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok()?, total.parse().ok()?))
}

fn compact_footer_context<'a>(row: &'a str, identity: &str) -> Option<(&'a str, &'a str)> {
    // The complete request group is right-aligned, with exactly two spaces
    // between capacity and identity. Permission/status text may precede it.
    let context = row.trim_end().strip_suffix(&format!("  {identity}"))?;
    let (leading, capacity) = context.rsplit_once(' ')?;
    let (status, percentage) = leading.rsplit_once(' ').unwrap_or(("", leading));
    let percent = percentage.strip_suffix('%')?;
    if (percent != "—" && percent.parse::<u64>().is_err())
        || capacity.is_empty()
        || (!status.trim().is_empty() && !status.ends_with(' '))
    {
        return None;
    }
    Some((percentage, capacity))
}

fn compact_fixture_usage_footer(row: &str) -> bool {
    compact_footer_context(row, "claude-opus-5 32k tokens")
        .is_some_and(|(_, capacity)| capacity == "~200k")
}

#[test]
fn compact_usage_fixture_matches_the_right_group_and_rejects_old_or_partial_footers() {
    for percent in ["—", "0", "1", "100"] {
        for left in [
            "  ",
            "  Ready · ? for shortcuts          ",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)  ",
        ] {
            assert!(compact_fixture_usage_footer(&format!(
                "{left}{percent}% ~200k  claude-opus-5 32k tokens"
            )));
        }
    }
    for obsolete in [
        "claude-opus-5 32k tokens · —% ~200k",
        "上下文 —% ~200k                  claude-opus-5 32k tokens",
        "上下文 —% ~200k  claude-opus-5 32k tokens",
        "—% ~200k                  claude-opus-5 32k tokens",
        "—% ~200k claude-opus-5 32k tokens",
        "—% ~200k  claude-opus-5 64k tokens",
        "—% ~200k  another-model 32k tokens",
        "—% 128k  claude-opus-5 32k tokens",
        "not-a-percent% ~200k  claude-opus-5 32k tokens",
        "Ready · ? for shortcuts —% ~200k  claude-opus-5 32k tokens",
        "—% ~200k",
        "claude-opus-5 32k tokens",
    ] {
        assert!(!compact_fixture_usage_footer(obsolete), "{obsolete}");
    }
}

impl ResizeCapture {
    fn new(initial: PtySize) -> Self {
        Self {
            bytes: Vec::new(),
            sizes: vec![(0, initial)],
        }
    }

    fn drain_available(&mut self, session: &mut PtySession) -> bool {
        let start = self.bytes.len();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0; 8192];
        loop {
            let available = session.output_available().expect("live ConPTY output pipe");
            if available == 0 {
                return self.bytes.len() > start;
            }
            assert!(Instant::now() < deadline, "ConPTY output did not drain");
            let room = buf.len().min(available as usize);
            let n = session.read_output(&mut buf[..room]).expect("drain output");
            assert!(n > 0, "ConPTY closed during capture");
            self.bytes.extend_from_slice(&buf[..n]);
        }
    }

    fn resize(&mut self, session: &mut PtySession, size: PtySize) {
        self.drain_available(session);
        let boundary = self.bytes.len();
        session.resize(size).expect("resize live ConPTY");
        self.sizes.push((boundary, size));
    }

    fn wait(
        &mut self,
        session: &mut PtySession,
        phase: &str,
        ready: impl Fn(&str) -> bool,
    ) -> String {
        let after = self.bytes.len();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if self.drain_available(session) {
                let view = screen_view_with_sizes(&self.bytes, &self.sizes);
                if ready(&view) {
                    return view;
                }
            }
            assert!(
                Instant::now() < deadline,
                "{phase}, sizes {:?}, after byte {after}:\n{}",
                self.sizes,
                screen_view_with_sizes(&self.bytes, &self.sizes)
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn composer_row(view: &str, marker: char, draft: &str) -> bool {
    view.lines().any(|line| {
        line.trim_start()
            .strip_prefix(marker)
            .is_some_and(|body| body.trim() == draft)
    })
}

/// The `/resume` picker's first line, which the renderer prints before any row.
const PICKER_TITLE: &str = "Resume Session";

/// True once `bytes` ends inside the picker's *first* filtered frame.
///
/// The idle loop paints a whole frame before every 200 ms poll
/// (`run_tui`'s `ui::render` + `InlineRenderer::draw_at`, which clears the
/// viewport and reprints every line). The frame that is on screen when the
/// test writes `Ctrl+B` can therefore still be the previous, unfiltered one;
/// asserting the off-branch row is absent from every relayed byte after the
/// keystroke is a race on that frame, not on the filter. A frame is parsed
/// from its title, and only counts once the footer is present: the row list
/// precedes the footer, so an unfiltered frame has already printed the
/// off-branch row by then. The filtered frame has the byline/row metadata and
/// no off-branch row.
fn filtered_picker_frame(bytes: &[u8]) -> bool {
    let text = screen_view(bytes);
    let Some(start) = text.rfind(PICKER_TITLE) else {
        return false;
    };
    let frame = &text[start..];
    frame.contains("on branch session")
        && !frame.contains("off branch session")
        && frame.contains("Ctrl+B to toggle branch")
}

/// The post-toggle picker frame the Ctrl+B assertions are about: the last
/// frame the picker painted before Enter closed it.
fn last_picker_frame(text: &str) -> &str {
    match text.rfind(PICKER_TITLE) {
        Some(start) => &text[start..],
        None => text,
    }
}

/// Kill the child once the evidence has been captured and return everything it
/// wrote. These cases pin the picker/command frame and its side effect; the
/// pre-existing tests above own the graceful-exit path, so this avoids a
/// host-timing race between the restore handler and the Ctrl+C double-press.
fn finish_killed(session: &mut PtySession, mut collected: Vec<u8>) -> Vec<u8> {
    session.terminate();
    if let Ok((tail, _code)) = session.read_until_exit(Duration::from_secs(30)) {
        collected.extend_from_slice(&tail);
    }
    collected
}

/// Move the `/resume` selection off the focused (newest) row with the picker's
/// own `j` binding, then Enter. `j`/`k` are the legacy list keys; an arrow-key
/// escape sequence written into the Windows console input would arrive as
/// three literal characters, so the fixture uses the binding the component
/// actually reads (`LogSelector.tsx`'s `useSelectState`).
#[test]
fn resume_picker_j_moves_the_selection_to_the_older_session() {
    let (cwd, config) = trusted_tui_scratch("resume-select");
    let newer = "33333333-3333-3333-3333-333333333333";
    let older = "44444444-4444-4444-4444-444444444444";
    let messages = serde_json::json!([
        {"role": "user", "content": "picker prompt"},
        {"role": "assistant", "content": "picker answer"}
    ]);
    seed_native_session(
        &config,
        &cwd,
        newer,
        "newer picker row",
        None,
        1_700_000_000_000,
        1_700_000_300_000,
        messages.clone(),
    );
    seed_native_session(
        &config,
        &cwd,
        older,
        "older picker row",
        None,
        1_700_000_000_000,
        1_700_000_100_000,
        messages,
    );

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relay = Vec::new();
    wait_for_overlay_frame(&mut session, &mut relay, &[PROMPT_FOOTER]);
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    wait_for_overlay_frame(
        &mut session,
        &mut relay,
        &[PICKER_TITLE, "❯ newer picker row", "older picker row"],
    );
    session
        .write_input(b"j")
        .expect("move the picker selection down");
    wait_for_overlay_frame(&mut session, &mut relay, &["❯ older picker row"]);
    session.write_input(b"\r").expect("select the older row");
    let resumed = format!("Resumed session: {older}");
    wait_for_overlay_frame(&mut session, &mut relay, &[&resumed]);
    let _ = finish_killed(&mut session, relay);
}

/// Bare `/rewind` mounts the MessageSelector core over the resumed session.
/// Enter opens the confirm stage, the next Enter selects the default
/// "Restore conversation" arm, and the host applies the truncation through the
/// existing session store. The assertion reads the session JSON back, so it
/// proves the selected message point, not only the painted frame.
#[test]
fn rewind_picker_restores_the_selected_message_point() {
    let (cwd, config) = trusted_tui_scratch("rewind-picker");
    let session_id = "55555555-5555-5555-5555-555555555555";
    let session_path = seed_native_session(
        &config,
        &cwd,
        session_id,
        "rewind picker session",
        None,
        1_700_000_000_000,
        1_700_000_400_000,
        serde_json::json!([
            {"role": "user", "content": "first live prompt"},
            {"role": "assistant", "content": "first live answer"},
            {"role": "user", "content": "second live prompt"},
            {"role": "assistant", "content": "second live answer"}
        ]),
    );

    let mut session = spawn_tui(&cwd, &config, &["--resume", session_id], &[]);
    let mut relay = Vec::new();
    wait_for_overlay_frame(&mut session, &mut relay, &[PROMPT_FOOTER]);
    session
        .write_input(b"/rewind\r")
        .expect("type the rewind command");
    wait_for_overlay_frame(
        &mut session,
        &mut relay,
        &[
            "Restore the code and/or conversation to the point before",
            "second live prompt",
            "❯ (current)",
        ],
    );
    eprintln!("Rewind initial picker:\n{}", screen_view(&relay));
    session
        .write_input(b"k")
        .expect("focus the second saved prompt");
    wait_for_overlay_frame(&mut session, &mut relay, &["❯ second live prompt"]);
    eprintln!("Rewind after moving focus:\n{}", screen_view(&relay));
    session
        .write_input(b"\r")
        .expect("open restore confirmation");
    wait_for_overlay_frame(
        &mut session,
        &mut relay,
        &[
            "Confirm you want to restore to the point before you sent this message:",
            "second live prompt",
            "Restore conversation",
        ],
    );
    eprintln!("Rewind confirmation:\n{}", screen_view(&relay));
    session
        .write_input(b"\r")
        .expect("restore the conversation");
    let saved_rewind = pump_until(&mut session, &mut relay, Duration::from_secs(30), |_| {
        std::fs::read(&session_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|saved| {
                saved["messages"]
                    .as_array()
                    .is_some_and(|messages| messages.len() == 2)
            })
    });
    let screen = screen_view(&relay);
    eprintln!("Rewind after accepting restore:\n{screen}");
    let _ = finish_killed(&mut session, relay);
    assert!(
        saved_rewind,
        "rewind did not commit the selected conversation point; screen:\n{screen}"
    );

    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap())
            .expect("the session JSON stays valid");
    let messages = saved
        .get("messages")
        .and_then(|messages| messages.as_array())
        .expect("the session keeps its messages array");
    assert_eq!(
        messages.len(),
        2,
        "restoring before the second prompt must leave the first turn only; \
         session={saved}"
    );
    assert_eq!(
        messages.last().and_then(|message| message.get("content")),
        Some(&serde_json::json!("first live answer")),
        "the newest turn was not the one removed; session={saved}"
    );
    assert!(
        !saved.to_string().contains("second live prompt"),
        "the truncated tail survived the save; session={saved}"
    );
}

/// `/resume` applies the resume-with-rename row filter
/// (`LogSelector.tsx:1485-1503`): a session with no custom title and no first
/// user prompt is not offered, while a nameless session with a prompt is
/// titled from that prompt through the `getLogDisplayTitle` chain. The empty
/// session is the newest row, so its absence is the filter, not ordering.
#[test]
fn resume_picker_drops_sessions_with_no_title_or_prompt() {
    let (cwd, config) = trusted_tui_scratch("resume-meaningful");
    seed_native_session(
        &config,
        &cwd,
        "dddddddd-dddd-dddd-dddd-dddddddddddd",
        "",
        None,
        1_700_000_000_000,
        1_700_000_200_000,
        serde_json::json!([
            {"role": "user", "content": "title from the first prompt"},
            {"role": "assistant", "content": "answer"}
        ]),
    );
    seed_native_session(
        &config,
        &cwd,
        "99999999-9999-9999-9999-999999999999",
        "",
        None,
        1_700_000_000_000,
        1_700_000_400_000,
        serde_json::json!([]),
    );

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    pump(&mut session, &mut relay, Duration::from_secs(4));

    let bytes = finish_killed(&mut session, relay);
    let text = screen_text(&bytes);
    assert!(
        text.contains("Resume Session"),
        "the /resume picker frame never painted; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("title from the first prompt"),
        "the nameless session was not titled from its first prompt; relayed={}",
        sample(&bytes)
    );
    assert!(
        !text.contains("99999999"),
        "a session with no title and no prompt must be filtered out; relayed={}",
        sample(&bytes)
    );
}

/// `Ctrl+B` filters `/resume` to the checked-out branch
/// (`LogSelector.tsx:1102-1107`, `:380-399`). The off-branch session is the
/// newest row and starts focused; after the toggle Enter must resume the
/// older on-branch row, which proves the predicate removed the focused row
/// rather than only painting a hint.
#[test]
fn resume_picker_ctrl_b_filters_to_the_checked_out_branch() {
    let (cwd, config) = trusted_tui_scratch("resume-branch");
    let initialized = std::process::Command::new("git")
        .args(["init", "-b", "r139-picker-branch"])
        .arg(&cwd)
        .status()
        .expect("git must run in this tree");
    assert!(initialized.success(), "git init failed");
    let committed = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["-c", "user.name=lane"])
        .args(["-c", "user.email=lane@example.invalid"])
        .args(["commit", "--allow-empty", "-m", "init"])
        .status()
        .expect("git commit must run");
    assert!(committed.success(), "git commit failed");

    seed_native_session(
        &config,
        &cwd,
        "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
        "on branch session",
        Some("r139-picker-branch"),
        1_700_000_000_000,
        1_700_000_100_000,
        serde_json::json!([
            {"role": "user", "content": "on branch prompt"},
            {"role": "assistant", "content": "on branch answer"}
        ]),
    );
    seed_native_session(
        &config,
        &cwd,
        "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
        "off branch session",
        Some("other-branch"),
        1_700_000_000_000,
        1_700_000_300_000,
        serde_json::json!([
            {"role": "user", "content": "off branch prompt"},
            {"role": "assistant", "content": "off branch answer"}
        ]),
    );

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut before = Vec::new();
    // The prompt footer only exists once the TUI owns the console. Typing
    // earlier is buffered by the console's cooked-mode line reader, which
    // consumes the Enter and leaves `/resume` unsubmitted, so a fixed sleep is
    // a race on a host loaded enough to delay the first frame.
    let ready = pump_until(
        &mut session,
        &mut before,
        Duration::from_secs(30),
        |bytes| screen_text(bytes).contains("? for shortcuts"),
    );
    assert!(
        ready,
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&before)
    );
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    // Wait for a complete pre-toggle frame (rows and footer), not a fixed
    // sleep that can stop mid-frame on a loaded host.
    let listed = pump_until(
        &mut session,
        &mut before,
        Duration::from_secs(30),
        |bytes| {
            let text = screen_text(bytes);
            text.contains("on branch session")
                && text.contains("off branch session")
                && text.contains("Ctrl+B to toggle branch")
        },
    );
    let before_text = screen_view(&before);
    assert!(
        listed,
        "the picker never painted both seeded rows and the branch hint; relayed={}",
        sample(before.as_slice())
    );
    assert!(
        before_text.contains("on branch session") && before_text.contains("off branch session"),
        "both seeded rows must paint before Ctrl+B; relayed={}",
        sample(before.as_slice())
    );
    assert!(
        before_text.contains("Ctrl+B to toggle branch"),
        "the branch hint was missing while the checked-out branch is known; relayed={}",
        sample(before.as_slice())
    );

    let mut after = before.clone();
    session
        .write_input(b"\x02")
        .expect("Ctrl+B toggles the branch filter");
    // See [`filtered_picker_frame`]: the keystroke can race the frame that
    // is already being printed, so the absence assertion runs on the first
    // *filtered* frame, not on every byte relayed after the key.
    let filtered = pump_until(&mut session, &mut after, Duration::from_secs(30), |bytes| {
        filtered_picker_frame(bytes)
    });
    // Snapshot the screen while the filtered picker is still mounted: Enter
    // closes it, and the final screen after resume no longer carries the
    // byline these assertions are about.
    let filtered_screen = screen_view(&after);
    session
        .write_input(b"\r")
        .expect("select the only remaining row");
    let resumed = pump_until(&mut session, &mut after, Duration::from_secs(30), |bytes| {
        screen_text(bytes).contains("Resumed session: ")
    });

    let bytes = finish_killed(&mut session, after);
    let text = screen_view(&bytes);
    assert!(
        filtered,
        "Ctrl+B never produced a filtered picker frame; relayed={}",
        sample(&bytes)
    );
    assert!(
        resumed,
        "Enter never reported a resume; relayed={}",
        sample(&bytes)
    );
    let post_toggle = last_picker_frame(&filtered_screen);
    assert!(
        post_toggle.contains("r139-picker-branch"),
        "the active filter byline did not paint; relayed={}",
        sample(&bytes)
    );
    assert!(
        !post_toggle.contains("off branch session"),
        "the off-branch row survived the Ctrl+B filter; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Resumed session: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
        "Enter must resume the on-branch row, not the newest off-branch row; relayed={}",
        sample(&bytes)
    );
    assert!(
        !text.contains("bbbbbbbb"),
        "the off-branch id must never reach the resume handler; relayed={}",
        sample(&bytes)
    );
}

/// `Ctrl+W` scopes `/resume` to the current worktree and back
/// (`LogSelector.tsx:400-417`, `:1109-1114`). The fixture is a real git
/// repository with one linked worktree; the linked worktree's session is the
/// newest row and is hidden by the default scope. Asserting that no pre-toggle
/// frame painted it, then that Enter after the toggle resumes it, proves the
/// predicate changed the row set rather than only painting a hint.
#[test]
fn resume_picker_ctrl_w_toggles_the_worktree_scope() {
    let (cwd, config) = trusted_tui_scratch("resume-worktree");
    let initialized = std::process::Command::new("git")
        .args(["init", "-b", "r150-picker-worktree"])
        .arg(&cwd)
        .status()
        .expect("git must run in this tree");
    assert!(initialized.success(), "git init failed");
    let committed = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["-c", "user.name=lane"])
        .args(["-c", "user.email=lane@example.invalid"])
        .args(["commit", "--allow-empty", "-m", "init"])
        .status()
        .expect("git commit must run");
    assert!(committed.success(), "git commit failed");

    let linked = scratch("resume-worktree-linked");
    // `git worktree add` wants to create the target directory itself.
    std::fs::remove_dir(&linked).expect("the empty linked target is removable");
    let added = std::process::Command::new("git")
        .arg("-C")
        .arg(&cwd)
        .args(["worktree", "add", "--detach"])
        .arg(&linked)
        .arg("HEAD")
        .status()
        .expect("git worktree add must run");
    assert!(added.success(), "git worktree add failed");

    seed_native_session(
        &config,
        &cwd,
        "aaaaaaaa-1500-4500-8500-000000000001",
        "current worktree row",
        None,
        1_700_000_000_000,
        1_700_000_100_000,
        serde_json::json!([
            {"role": "user", "content": "current worktree prompt"},
            {"role": "assistant", "content": "current worktree answer"}
        ]),
    );
    let linked_session = seed_native_session(
        &config,
        &linked,
        "bbbbbbbb-1500-4500-8500-000000000002",
        "linked worktree row",
        None,
        1_700_000_000_000,
        1_700_000_300_000,
        serde_json::json!([
            {"role": "user", "content": "linked worktree prompt"},
            {"role": "assistant", "content": "linked worktree answer"}
        ]),
    );
    // `seed_native_session` records the scratch cwd; point this row at the
    // linked worktree, which is the path the worktree predicate compares.
    let raw = std::fs::read_to_string(&linked_session).expect("linked session read");
    let json: serde_json::Value = serde_json::from_str(&raw).expect("linked session JSON");
    assert_eq!(
        json["metadata"]["cwd"].as_str(),
        Some(linked.to_string_lossy().as_ref()),
        "the seeded linked-worktree row must carry that worktree's cwd"
    );

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut before = Vec::new();
    let ready = pump_until(
        &mut session,
        &mut before,
        Duration::from_secs(30),
        |bytes| screen_text(bytes).contains("? for shortcuts"),
    );
    assert!(
        ready,
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&before)
    );
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    let listed = pump_until(
        &mut session,
        &mut before,
        Duration::from_secs(30),
        |bytes| {
            let text = screen_text(bytes);
            text.contains("current worktree row") && text.contains("Ctrl+W to show all worktrees")
        },
    );
    let before_text = screen_view(&before);
    assert!(
        listed,
        "the picker never painted the current-worktree row and hint; relayed={}",
        sample(before.as_slice())
    );
    assert!(
        !before_text.contains("linked worktree row"),
        "the default scope must not paint the linked worktree's row; relayed={}",
        sample(before.as_slice())
    );

    let mut after = before.clone();
    session
        .write_input(b"\x17")
        .expect("Ctrl+W shows all worktrees");
    // The frame on screen when Ctrl+W is written can still be the pre-toggle
    // one; wait for a full post-toggle frame with both rows and the inverted
    // hint, the same frame discipline [`filtered_picker_frame`] uses.
    let hint_flipped = pump_until(&mut session, &mut after, Duration::from_secs(30), |bytes| {
        screen_view(bytes)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains("Ctrl+W to show current worktree")
    });
    let widened = pump_until(&mut session, &mut after, Duration::from_secs(5), |bytes| {
        let text = screen_view(bytes);
        [PICKER_TITLE, "linked worktree row", "current worktree row"]
            .iter()
            .all(|needle| text.contains(needle))
    });
    let after_toggle = screen_view(&after);
    eprintln!(
        "Resume Ctrl+W cwd={}, linked={}\nbefore:\n{before_text}\nafter:\n{after_toggle}",
        cwd.display(),
        linked.display()
    );
    assert!(
        hint_flipped && widened,
        "Ctrl+W outcome: hint_flipped={hint_flipped}, both_rows={widened}, cwd={}, linked={}\nbefore:\n{before_text}\nafter:\n{after_toggle}",
        cwd.display(),
        linked.display()
    );
    session
        .write_input(b"\r")
        .expect("select the linked worktree row");
    let resumed = pump_until(&mut session, &mut after, Duration::from_secs(30), |bytes| {
        screen_text(bytes).contains("Resumed session: bbbbbbbb-1500-4500-8500-000000000002")
    });

    let bytes = finish_killed(&mut session, after);
    assert!(
        widened,
        "Ctrl+W never produced a frame with both worktrees; relayed={}",
        sample(&bytes)
    );
    assert!(
        resumed,
        "Enter after Ctrl+W must resume the linked worktree's row; relayed={}",
        sample(&bytes)
    );
}

/// `/resume` previews and renames a legacy `~/.doge` walker row
/// (`LogSelector.tsx:1127-1132` / `:1122-1125`). Ctrl+V reads the
/// transcript through the read-only legacy reader; Ctrl+R imports the row
/// (the `~/.doge` file stays byte-identical) and then persists the custom
/// title through the native store, which the assertion reads back.
#[test]
fn resume_picker_previews_and_renames_a_legacy_transcript() {
    let (cwd, config) = trusted_tui_scratch("resume-legacy");
    let session_id = "cccccccc-1500-4500-8500-000000000003";
    let transcript = seed_legacy_transcript(
        &config,
        &cwd,
        session_id,
        "legacy pty prompt",
        "legacy pty answer",
    );
    let original_transcript = std::fs::read_to_string(&transcript).expect("legacy transcript read");

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    let ready = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| screen_text(bytes).contains("? for shortcuts"),
    );
    assert!(
        ready,
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"/resume\r")
        .expect("type the resume command");
    let listed = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| screen_text(bytes).contains("legacy pty prompt"),
    );
    assert!(
        listed,
        "the walker's legacy row never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"\x16")
        .expect("Ctrl+V opens the preview");
    let previewed = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| {
            let text = screen_text(bytes);
            text.contains("Resume Session") && text.contains("legacy pty answer")
        },
    );
    assert!(
        previewed,
        "Ctrl+V did not read the legacy transcript; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"\x1b")
        .expect("Esc closes the preview");
    let back_to_list = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| {
            let view = screen_view(bytes);
            view.contains(PICKER_TITLE)
                && view.contains("Ctrl+R to rename")
                && view.contains("legacy pty prompt")
        },
    );
    assert!(
        back_to_list,
        "Esc never returned from the preview to the list; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"\x12")
        .expect("Ctrl+R opens the rename view");
    let renaming = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| screen_view(bytes).contains("Rename session:"),
    );
    assert!(
        renaming,
        "Ctrl+R never opened the rename view on the legacy row; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"legacy renamed by pty")
        .expect("type the new title");
    let echoed = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| screen_view(bytes).contains("legacy renamed by pty"),
    );
    assert!(
        echoed,
        "the rename view never echoed the typed title; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"\r")
        .expect("Enter saves the new title");
    let saved_frame = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| {
            let view = screen_view(bytes);
            view.contains(PICKER_TITLE)
                && view.contains("legacy renamed by pty")
                && !view.contains("Rename session:")
        },
    );
    assert!(
        saved_frame,
        "the picker never repainted after the legacy rename save; relayed={}",
        sample(&relayed)
    );

    let bytes = finish_killed(&mut session, relayed);
    let native = config
        .join("data")
        .join("sessions")
        .join(format!("{session_id}.json"));
    assert!(
        native.is_file(),
        "renaming a legacy row must import it into the native store; relayed={}",
        sample(&bytes)
    );
    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&native).expect("the imported session JSON reads"),
    )
    .expect("the imported session JSON stays valid");
    assert_eq!(
        saved.get("name").and_then(|name| name.as_str()),
        Some("legacy renamed by pty"),
        "the host did not persist the legacy row's custom title; session={saved}"
    );
    assert_eq!(
        std::fs::read_to_string(&transcript).expect("legacy transcript re-read"),
        original_transcript,
        "the legacy transcript must stay read-only during preview and rename"
    );
}

/// `/agents` mounts the read-only `AgentsMenu` port (P1): the layered agent
/// registry grouped by source, with Enter opening a detail page. The editor
/// and create/delete wizards remain later slices.
#[test]
fn agents_command_lists_the_built_in_agents() {
    let (cwd, config) = trusted_tui_scratch("agents-listing");
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session
        .write_input(b"/agents\r")
        .expect("type the agents command");
    let listed = pump_until(&mut session, &mut relay, Duration::from_secs(20), |bytes| {
        let text = screen_view(bytes);
        text.lines().any(|row| row.trim() == "Agents")
            && text.contains("Built-in (always available):")
            && text.contains("general-purpose")
    });
    let screen = screen_view(&relay);
    let _ = finish_killed(&mut session, relay);
    assert!(
        listed,
        "the Agents overlay did not list the built-in general-purpose agent; screen:\n{screen}"
    );
}

/// `/ide open` with two reachable IDEs mounts the selector, launches the
/// chosen row through legacy's manual-open arm, and Esc reports the legacy
/// cancellation line. The listeners are real sockets, because discovery's
/// reachability probe is a 150 ms TCP connect.
#[test]
fn ide_open_picker_lists_reachable_ides_and_cancels() {
    let (cwd, config) = trusted_tui_scratch("ide-open-picker");
    let first = TcpListener::bind("127.0.0.1:0").expect("first IDE listener");
    let second = TcpListener::bind("127.0.0.1:0").expect("second IDE listener");
    let first_port = first.local_addr().unwrap().port();
    let second_port = second.local_addr().unwrap().port();
    let ide_dir = config.join("ide");
    std::fs::create_dir_all(&ide_dir).unwrap();
    for (port, name) in [(first_port, "GoLand"), (second_port, "IntelliJ IDEA")] {
        std::fs::write(
            ide_dir.join(format!("{port}.lock")),
            serde_json::json!({
                "ideName": name,
                "pid": std::process::id(),
                "port": port,
                "transport": "ws",
                "workspaceFolders": [cwd.to_string_lossy()],
            })
            .to_string(),
        )
        .unwrap();
    }

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/ide open\r")
        .expect("type the ide open command");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| {
                let text = screen_view(bytes);
                text.contains("Select an IDE to open the project")
                    && text.contains("GoLand")
                    && text.contains("IntelliJ IDEA")
            }
        ),
        "the IDE selector never painted; relayed={}",
        sample(&relayed)
    );

    // Candidates sort by name: GoLand is focused, `j` moves to IntelliJ.
    session.write_input(b"j").expect("move the IDE focus");
    session.write_input(b"\r").expect("confirm the IDE row");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes)
                .contains("Please open the project manually in IntelliJ IDEA:")
        ),
        "the confirmed row did not take the manual-open arm; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/ide open\r")
        .expect("reopen the IDE selector");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes).contains("Select an IDE to open the project")
        ),
        "the selector did not reopen; relayed={}",
        sample(&relayed)
    );
    session.write_input(b"\x1b").expect("cancel the selector");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes).contains("Exited without opening IDE")
        ),
        "the cancellation line never painted; relayed={}",
        sample(&relayed)
    );

    let _ = first;
    let _ = second;
    let (bytes, code) = quit_with_double_ctrl_c(&mut session, relayed);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
}

/// `/tasks` mounts the read-only `BackgroundTasks` list in the TUI; an empty
/// isolated registry must show the dialog's empty state.
#[test]
fn tasks_command_mounts_the_empty_background_tasks_picker() {
    let (cwd, config) = trusted_tui_scratch("tasks-listing");
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session
        .write_input(b"/tasks\r")
        .expect("type the tasks command");
    pump(&mut session, &mut relay, Duration::from_secs(4));

    let bytes = finish_killed(&mut session, relay);
    let text = screen_text(&bytes);
    assert!(
        text.contains("Background tasks") && text.contains("No tasks currently running"),
        "the isolated registry's empty state did not render; relayed={}",
        sample(&bytes)
    );
}

/// `/thinkback-play` is registered and deliberately bails when the plugin is
/// not installed. Legacy `thinkback-play.ts:24-38` produces the same sentence;
/// the full-screen player itself is only reached once `/think-back` has
/// installed the plugin, which this fixture does not fake.
#[test]
fn thinkback_play_reports_the_missing_plugin() {
    let (cwd, config) = trusted_tui_scratch("thinkback");
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session
        .write_input(b"/thinkback-play\r")
        .expect("type the thinkback-play command");
    pump(&mut session, &mut relay, Duration::from_secs(4));

    let bytes = finish_killed(&mut session, relay);
    let text = screen_text(&bytes);
    assert!(
        text.contains("Thinkback plugin not installed. Run /think-back first to install it."),
        "the deliberate missing-plugin bail did not reach the real TUI; relayed={}",
        sample(&bytes)
    );
}

/// `ctrl+T` expands the `TaskListV2` panel from `TaskStore`, the file-backed
/// list `useTasksV2` reads. `CLAUDE_CODE_TASK_LIST_ID` selects the seeded list
/// (`getTaskListId`'s highest-priority term), and the panel poller reads it
/// before the first frame, so the row asserts the live poller, not a static
/// render.
#[test]
fn ctrl_t_expands_the_file_backed_task_panel() {
    let (cwd, config) = trusted_tui_scratch("task-panel");
    let tasks = config.join("tasks").join("pty-panel");
    std::fs::create_dir_all(&tasks).expect("task list directory");
    std::fs::write(
        tasks.join("1.json"),
        serde_json::json!({
            "id": "1",
            "subject": "pty panel task",
            "description": "seeded by the r136 PTY fixture",
            "status": "in_progress",
            "blocks": [],
            "blockedBy": []
        })
        .to_string(),
    )
    .expect("task JSON written");

    let mut session = spawn_tui(
        &cwd,
        &config,
        &[],
        &[("CLAUDE_CODE_TASK_LIST_ID", "pty-panel")],
    );
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session
        .write_input(b"\x14")
        .expect("ctrl+T expands the task panel");
    pump(&mut session, &mut relay, Duration::from_secs(3));

    let bytes = finish_killed(&mut session, relay);
    let text = screen_text(&bytes);
    assert!(
        text.contains("pty panel task"),
        "ctrl+T did not render the seeded TaskStore row; relayed={}",
        sample(&bytes)
    );
}

/// R154 L2's remaining leg: the `v` transcript handoff is seam-tested in
/// `tty.rs`, but nothing drove it through the shipped binary. This runs the
/// whole child path with `$EDITOR` pointed at a recorder `.cmd` — a script that
/// saves its argument and a copy of the file — so the assertion covers the real
/// key → temp-file → editor-argv chain without launching a real editor.
#[test]
fn transcript_v_handoff_reaches_a_recorder_editor_through_the_pty() {
    let (cwd, config) = trusted_tui_scratch("transcript-editor");
    let temp = scratch("transcript-editor-temp");
    // A bare editor name (no spaces) keeps `cmd /S /C` and the MSVCRT quoting
    // in `spawn_editor_invocation` out of the assertion: the child finds the
    // script in its own cwd, which is what legacy's `EDITOR` path assumes.
    std::fs::write(
        cwd.join("w7rec.cmd"),
        concat!(
            "@echo off\r\n",
            "type \"%~1\" > \"%~dp0editor-content.txt\" || exit /b 1\r\n",
            "> \"%~dp0editor-arg.txt\" echo %~1 || exit /b 1\r\n",
            "> \"%~dp0editor-done.txt\" echo done\r\n",
        ),
    )
    .expect("recorder script written");
    let temp_arg = temp.to_string_lossy().into_owned();
    let mut session = spawn_tui(
        &cwd,
        &config,
        &[],
        &[
            ("EDITOR", r".\w7rec.cmd"),
            ("VISUAL", ""),
            ("TEMP", temp_arg.as_str()),
            ("TMP", temp_arg.as_str()),
        ],
    );
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    // Every submit lands in prompt history; the transcript view falls back to
    // that history until the host reports turn rows, so the dump has real text
    // without a model request.
    session
        .write_input(b"/agents\r")
        .expect("type the agents command");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            screen_text(bytes).contains("Built-in (always available):")
        }),
        "the /agents output never painted; relayed={}",
        sample(&relay)
    );
    // ctrl+o is the only screen where bare `v` is the editor handoff.
    session.write_input(b"\x0f").expect("open the transcript");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(15), |bytes| {
            screen_text(bytes).contains("Showing detailed transcript")
        }),
        "ctrl+o did not open the transcript screen; relayed={}",
        sample(&relay)
    );
    session
        .write_input(b"v")
        .expect("hand the transcript to EDITOR");
    let arg_path = cwd.join("editor-arg.txt");
    let done_path = cwd.join("editor-done.txt");
    // A redirection creates the argument file before echo writes it. Wait
    // for the following command so killing the PTY cannot truncate that write.
    let handoff = pump_until(&mut session, &mut relay, Duration::from_secs(30), |_| {
        done_path.exists()
    });
    if !handoff {
        let exit = session.try_wait().ok().flatten();
        panic!(
            "the v handoff never reached the recorder editor; exit={exit:?} \
             arg_exists={} done_exists={} relayed={} relayed_text={}",
            arg_path.exists(),
            done_path.exists(),
            sample(&relay),
            screen_text(&relay)
        );
    }

    finish_killed(&mut session, relay);
    let arg = std::fs::read_to_string(&arg_path).expect("the editor argument was recorded");
    let arg = arg.trim();
    assert!(
        arg.starts_with(&temp_arg),
        "the transcript temp file must live under the child's %TEMP%; arg={arg:?} temp={temp:?}"
    );
    let name = Path::new(arg)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    assert!(
        name.starts_with("cc-transcript-") && name.ends_with(".txt"),
        "legacy's transcript name shape is `cc-transcript-<millis>.txt`; arg={arg:?}"
    );
    let dumped = std::fs::read_to_string(cwd.join("editor-content.txt"))
        .expect("the recorder copied the transcript file");
    assert!(
        dumped.contains("/agents"),
        "the dump must contain the transcript row; file={dumped:?}"
    );
    assert!(
        !dumped.contains('\u{1b}'),
        "the dump is plain text, never ANSI; file={dumped:?}"
    );
}

/// R154 L4's remaining leg: the prompt-editor handoff (`ctrl+g`) was only
/// seam-tested with a fixture editor. This drives the shipped binary with
/// `$EDITOR` pointed at a recorder `.cmd`, so the assertion covers the real
/// key → `claude-prompt-<uuid>.md` write → editor-argv → read-back chain.
#[test]
fn ctrl_g_prompt_handoff_reaches_a_recorder_editor_through_the_pty() {
    let (cwd, config) = trusted_tui_scratch("prompt-editor");
    let temp = scratch("prompt-editor-temp");
    // A bare editor name (no spaces) keeps `cmd /S /C` and the MSVCRT quoting
    // in `Editor::run` out of the assertion: the child finds the script in its
    // own cwd, which is what legacy's `EDITOR` path assumes.
    std::fs::write(
        cwd.join("w7g.cmd"),
        concat!(
            "@echo off\r\n",
            "> \"%~dp0prompt-editor-arg.txt\" echo %~1\r\n",
            "type \"%~1\" > \"%~dp0prompt-editor-content.txt\"\r\n",
            // `set /p` writes its prompt without a trailing newline, so the
            // read-back is one plain line. A CRLF tail would leave the renderer
            // a stray `\r` to place after `finish_content` drops only the `\n`.
            "(set /p =\"edited by ctrl+g\"<nul)>\"%~1\"\r\n",
            // `set /p` fails with errorlevel 1 at EOF; `Editor::run` treats a
            // non-zero exit as an error and never reads the file back, so the
            // recorder must force success explicitly.
            "exit /b 0\r\n",
        ),
    )
    .expect("prompt-editor recorder written");
    let temp_arg = temp.to_string_lossy().into_owned();
    let mut session = spawn_tui(
        &cwd,
        &config,
        &[],
        &[
            ("EDITOR", r".\w7g.cmd"),
            ("VISUAL", ""),
            ("TEMP", temp_arg.as_str()),
            ("TMP", temp_arg.as_str()),
        ],
    );
    let mut relay = Vec::new();
    let ready = pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
        screen_text(bytes).contains("? for shortcuts")
    });
    assert!(
        ready,
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&relay)
    );
    session
        .write_input(b"lane w7b prompt")
        .expect("type the prompt to edit");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(15), |bytes| {
            composer_row(&screen_view(bytes), '❯', "lane w7b prompt")
        }),
        "the typed prompt never painted; screen:\n{}",
        screen_view(&relay)
    );
    session.write_input(b"\x07").expect("ctrl+g opens $EDITOR");
    let arg_path = cwd.join("prompt-editor-arg.txt");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            arg_path.exists() && composer_row(&screen_view(bytes), '❯', "edited by ctrl+g")
        }),
        "the ctrl+g handoff never reached the recorder editor or its edit was \
         not read back; relayed={}",
        sample(&relay)
    );

    let bytes = finish_killed(&mut session, relay);
    let arg = std::fs::read_to_string(&arg_path).expect("the editor argument was recorded");
    let arg = arg.trim();
    assert!(
        arg.starts_with(&temp_arg),
        "the prompt temp file must live under the child's %TEMP%; arg={arg:?} temp={temp:?}"
    );
    let name = Path::new(arg)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    assert!(
        name.starts_with("claude-prompt-") && name.ends_with(".md"),
        "legacy's prompt temp name shape is `claude-prompt-<uuid>.md`; arg={arg:?}"
    );
    let dumped = std::fs::read_to_string(cwd.join("prompt-editor-content.txt"))
        .expect("the recorder copied the prompt file");
    assert!(
        dumped.contains("lane w7b prompt"),
        "the editor must receive the prompt the user had typed; file={dumped:?}"
    );
    assert!(
        !dumped.contains('\u{1b}'),
        "the prompt file is plain text, never ANSI; file={dumped:?}"
    );
    assert!(
        composer_row(&screen_view(&bytes), '❯', "edited by ctrl+g"),
        "the edited prompt must remain in the composer:\n{}",
        screen_view(&bytes)
    );
}

/// `/plan open` reaches the plan-file editor seam through the shipped binary.
///
/// `rust/plan_file.rs`'s `OPEN_RECORD_ENV` arm runs before any spawn, so this
/// drives the whole chain — resumed session → `metadata.plan_slug` →
/// `<config>/plans/<slug>.md` → `/plan` (plan mode) → `/plan open` — and reads
/// the record rather than trusting a painted status line. `$EDITOR`/`$VISUAL`
/// point at the same kind of `.cmd` recorder
/// `ctrl_g_prompt_handoff_reaches_a_recorder_editor_through_the_pty` proves is
/// launchable, so the absent marker means no real editor started instead of
/// only that the record was written.
#[test]
fn plan_open_handoff_records_the_seeded_plan_path_through_the_pty() {
    let (cwd, config) = trusted_tui_scratch("plan-open-handoff");
    let slug = "w7c-plan-open";
    let plan_path = config.join("plans").join(format!("{slug}.md"));
    std::fs::create_dir_all(plan_path.parent().expect("plans directory")).expect("plans dir");
    std::fs::write(&plan_path, "# W7C plan\n\nhand off, never edit\n").expect("plan file");

    // A resumed session supplies the slug: the startup arm in `main.rs` reads
    // `metadata.plan_slug` before `SessionState` is handed to the TUI, the same
    // seed `tests/plan_file_fixture.rs` writes.
    let session_id = "77777777-7777-4777-8777-777777777777";
    let session_path = seed_native_session(
        &config,
        &cwd,
        session_id,
        "w7c plan open session",
        None,
        1_700_000_000_000,
        1_700_000_100_000,
        serde_json::json!([
            {"role": "user", "content": "w7c plan seed"},
            {"role": "assistant", "content": "w7c plan answer"}
        ]),
    );
    let mut session_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).expect("session reads"))
            .expect("session JSON stays valid");
    session_json["metadata"]["plan_slug"] = serde_json::json!(slug);
    std::fs::write(&session_path, session_json.to_string()).expect("plan slug written");

    // The negative control: this recorder writes a marker when launched, and
    // the ctrl+g leg proves the editor launcher runs exactly this shape. The
    // plan-file seam must answer `CODENESS_PLAN_OPEN_RECORD` before it.
    std::fs::write(
        cwd.join("w7c-editor.cmd"),
        concat!(
            "@echo off\r\n",
            "> \"%~dp0w7c-editor-launched.txt\" echo launched\r\n",
            "exit /b 0\r\n",
        ),
    )
    .expect("editor recorder written");
    let editor_marker = cwd.join("w7c-editor-launched.txt");
    let record_path = cwd.join("plan-open-record.txt");
    let record_arg = record_path.to_string_lossy().into_owned();
    let plan_arg = plan_path.to_string_lossy().into_owned();
    let columns = u16::try_from(plan_arg.chars().map(char_width).sum::<usize>() + 12)
        .expect("the seeded plan path fits the pseudo-console dimensions")
        .max(120);

    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", session_id],
        &[
            ("CODENESS_PLAN_OPEN_RECORD", record_arg.as_str()),
            ("EDITOR", "w7c-editor.cmd"),
            ("VISUAL", "w7c-editor.cmd"),
        ],
        PtySize::new(columns, 30).unwrap(),
    );
    let mut relay = Vec::new();
    let ready = pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
        screen_text(bytes).contains("? for shortcuts")
    });
    assert!(
        ready,
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&relay)
    );

    // `/plan` is the plan-mode entry legacy requires before `open`. The first
    // call enables plan mode (legacy's `currentMode !== 'plan'` arm); the
    // second call is the display arm, which must name the seeded slug.
    session.write_input(b"/plan\r").expect("enter plan mode");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            let text = screen_text(bytes);
            text.contains("Enabled plan mode") || text.contains("Current Plan")
        }),
        "the first `/plan` neither enabled plan mode nor displayed a plan; relayed={}",
        sample(&relay)
    );
    session
        .write_input(b"/plan\r")
        .expect("display the current plan");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            let text = screen_text(bytes);
            text.contains("Current Plan") && text.contains(&plan_arg)
        }),
        "the plan display never named the seeded plan file {plan_arg:?}; relayed={}",
        sample(&relay)
    );

    session
        .write_input(b"/plan open\r")
        .expect("hand the plan to the editor seam");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            record_path.is_file() && screen_text(bytes).contains("Opened plan in editor:")
        }),
        "`/plan open` never reached `CODENESS_PLAN_OPEN_RECORD` or reported the \
         handoff; record_exists={} relayed={}",
        record_path.is_file(),
        sample(&relay)
    );

    let bytes = finish_killed(&mut session, relay);
    let text = screen_text(&bytes);
    assert!(
        text.contains("Opened plan in editor:"),
        "the open arm never ran; relayed={}",
        sample(&bytes)
    );
    let recorded: Vec<String> = std::fs::read_to_string(&record_path)
        .expect("the plan-open record exists")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    assert_eq!(
        recorded,
        vec![plan_arg.clone()],
        "the seam must record the seeded plan path exactly once"
    );
    assert!(
        !editor_marker.exists(),
        "a real editor was launched even though the record seam was armed: {}",
        editor_marker.display()
    );
    assert_eq!(
        std::fs::read_to_string(&plan_path).expect("the seeded plan re-reads"),
        "# W7C plan\n\nhand off, never edit\n",
        "`/plan open` is read-only and must not rewrite the plan file"
    );
}

/// Trust the repository root the PTY scratch tree lives under. Scratch cwds
/// are below it, and workspace trust is keyed by the git root when the cwd is
/// inside a repository (`rust/config.rs:5989`).
fn trust_manifest_root(config: &Path) {
    let key = |path: &Path| {
        path.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_owned()
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut projects = serde_json::Map::new();
    projects.insert(
        key(manifest),
        serde_json::json!({"hasTrustDialogAccepted": true}),
    );
    std::fs::write(
        config.join("config.json"),
        serde_json::json!({"projects": projects}).to_string(),
    )
    .expect("trust config written");
}

/// The live `/` typeahead reads the ancestor-aware command catalog
/// (`command_registry::discover_commands` walks `.codeness`/`.claude` up to the
/// git boundary). The child runs in `workspace/child`, `HOME` is a sibling of
/// `workspace` — the project walk stops *before* home — and the command exists
/// only at `workspace/.claude/commands`.
///
/// A slash query must paint the ancestor command and its description in the
/// live multi-row suggestion menu, not merely the prompt or an idle footer.
#[test]
fn slash_typeahead_lists_an_ancestor_command() {
    let base = scratch("typeahead-ancestor");
    let home = base.join("home");
    let workspace = base.join("workspace");
    let child = workspace.join("child");
    std::fs::create_dir_all(&home).expect("home dir");
    std::fs::create_dir_all(workspace.join(".claude/commands")).expect("ancestor commands dir");
    std::fs::create_dir_all(&child).expect("child cwd");
    std::fs::write(
        workspace.join(".claude/commands/r144-ancestor-typeahead.md"),
        "---\ndescription: Ancestor command from lane r144\n---\nSay ancestor.\n",
    )
    .expect("ancestor command written");

    let config = scratch("typeahead-ancestor-config");
    trust_manifest_root(&config);

    let mut session = spawn_tui_with_home(&child, &home, &config, &[], &[]);
    let mut relay = Vec::new();
    pump(&mut session, &mut relay, Duration::from_secs(3));
    session.write_input(b"/").expect("type a bare slash");
    let live = pump_until(&mut session, &mut relay, Duration::from_secs(20), |bytes| {
        screen_view(bytes)
            .lines()
            .filter(|line| line.starts_with("  /"))
            .count()
            >= 2
    });
    assert!(
        live,
        "a bare `/` did not mount multiple suggestion rows in {}; screen:\n{}",
        child.display(),
        screen_view(&relay)
    );

    session
        .write_input(b"r144-anc")
        .expect("narrow the typeahead to the ancestor command");
    let found = pump_until(&mut session, &mut relay, Duration::from_secs(20), |bytes| {
        screen_view(bytes).lines().any(|line| {
            line.contains("/r144-ancestor-typeahead")
                && line.contains("Ancestor command from lane r144")
        })
    });
    assert!(
        found,
        "the ancestor command and description did not share a suggestion row in {}; screen:\n{}",
        child.display(),
        screen_view(&relay)
    );
    let _ = finish_killed(&mut session, relay);
}

/// The live `@` search merges the Markdown files from `CLAUDE_CONFIG_DIRECTORIES`
/// (`getClaudeConfigFiles`, `fileSuggestions.ts:445-455`) into the project walk.
/// The file exists only under the isolated legacy config home, so a painted
/// filename proves the config-root consumer is on the TUI path, not just in the
/// module's own test.
#[test]
fn at_typeahead_lists_a_config_directory_file() {
    let base = scratch("atc");
    let home = base.join("home");
    let child = base.join("project");
    std::fs::create_dir_all(&home).expect("home dir");
    std::fs::create_dir_all(&child).expect("project dir");

    let config = scratch("atc-config");
    let commands = config.join("legacy").join("commands");
    std::fs::create_dir_all(&commands).expect("legacy commands dir");
    let file = commands.join("r144-at.md");
    std::fs::write(&file, "Config-only suggestion\n").expect("config markdown written");
    trust_manifest_root(&config);

    let size = PtySize::new(300, 30).unwrap();
    let mut session = spawn_tui_at(&child, &home, &config, &[], &[], size);
    let mut relay = Vec::new();
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(20), |bytes| {
            screen_view_at(bytes, size).contains(PROMPT_FOOTER)
        }),
        "no prompt in {}; screen:\n{}",
        child.display(),
        screen_view_at(&relay, size)
    );
    session
        .write_input(b"@r144-at")
        .expect("type an @ query for the config-only file");
    let path = file.to_string_lossy().replace('\\', "/");
    let candidate = format!("+ {path}");
    let found = pump_until(&mut session, &mut relay, Duration::from_secs(20), |bytes| {
        screen_view_at(bytes, size).contains(&candidate)
    });
    assert!(
        found,
        "the config-only Markdown file did not appear as an @ candidate in {}; screen:\n{}",
        child.display(),
        screen_view_at(&relay, size)
    );
    session.write_input(b"\x1b").unwrap();
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(10), |bytes| {
            let view = screen_view_at(bytes, size);
            composer_row(&view, '❯', "@r144-at") && !view.contains(&candidate)
        }),
        "Esc reopened the menu or changed the draft:\n{}",
        screen_view_at(&relay, size)
    );
    session.write_input(b".").unwrap();
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(10), |bytes| {
            let view = screen_view_at(bytes, size);
            composer_row(&view, '❯', "@r144-at.") && view.contains(&candidate)
        }),
        "editing the dismissed query did not restore its match:\n{}",
        screen_view_at(&relay, size)
    );
    session
        .write_input(b"\t")
        .expect("complete the file reference");
    let completed = format!("@{path}");
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(10), |bytes| {
            composer_row(&screen_view_at(bytes, size), '❯', &completed)
        }),
        "Tab did not insert the full config-only path in {}; screen:\n{}",
        child.display(),
        screen_view_at(&relay, size)
    );
    session.write_input(b"\x15").unwrap();
    let (bytes, code) = quit_with_exit_command(&mut session, relay);
    assert_eq!(code, 0, "{}", sample(&bytes));
}
// ---------------------------------------------------------------------------
// 9. The settings overlays: `/theme`, `/hooks`, `/permissions`.
//
// These are full-screen `ui::render` branches (`rust/tty.rs:10795-10824`), not
// textual handlers: mounting one takes the keyboard away from the prompt, and
// only its own `Close` arm writes a status and gives the frame back. `/config`
// already has 80/120 golden snapshots (`tests/golden/fast100/tui_config_*.txt`),
// so these legs cover the three screens the matrix still lists as bare.
// ---------------------------------------------------------------------------

/// The main view's idle footer, which is what the prompt paints once no
/// overlay owns the frame and no host status has replaced the hint.
const PROMPT_FOOTER: &str = "? for shortcuts";

/// True when one painted row is exactly the focused row for `label`: the `❯`
/// marker, the label, and nothing after it. `trim` drops the one-column indent
/// the unfocused rows carry, so a focus assertion cannot match a *different*
/// row whose label merely starts with these words (`Dark mode` vs `Dark mode
/// (colorblind-friendly)`).
fn focused_row_is(text: &str, label: &str) -> bool {
    text.lines().any(|line| line.trim() == label)
}

/// Ctrl-C twice is the TUI's own graceful exit: the first press arms the hint,
/// the second inside the double-press window quits with code 0. If an overlay
/// still owned the keyboard, the first press would merely cancel *it* and the
/// child would never exit inside the timeout — so this doubles as the proof
/// that the prompt has the keyboard back.
fn quit_with_double_ctrl_c(session: &mut PtySession, collected: Vec<u8>) -> (Vec<u8>, u32) {
    session.write_input(b"\x03").expect("arm the exit hint");
    thread::sleep(Duration::from_millis(150));
    session.write_input(b"\x03").expect("second Ctrl+C exits");
    wait_for_exit(session, collected, "double Ctrl+C")
}

/// `/exit` is the TUI's command-path quit: `slash::dispatch` answers
/// `Action::Quit`, and the loop must leave with code 0, exactly like the double
/// Ctrl-C. The host's request handler treats `Quit` as a no-op, so a loop that
/// forwards it to the handler hangs here with the prompt still live.
fn quit_with_exit_command(session: &mut PtySession, collected: Vec<u8>) -> (Vec<u8>, u32) {
    session.write_input(b"/exit\r").expect("type /exit");
    wait_for_exit(session, collected, "/exit")
}

/// Wait for the child to leave, draining its console the whole time.
///
/// The failure carries every relayed byte, including whatever the TUI painted
/// after the quit gesture: a timeout here is the proof that the gesture never
/// reached the idle loop (or that the loop never acted on it), and the tail is
/// where that evidence lives.
fn wait_for_exit(
    session: &mut PtySession,
    mut collected: Vec<u8>,
    gesture: &str,
) -> (Vec<u8>, u32) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut buffer = [0u8; 8192];
    loop {
        match session.try_wait().expect("the pty child handle is live") {
            Some(code) => {
                while let Some(available) = session.output_available() {
                    if available == 0 {
                        break;
                    }
                    match session.read_output(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => collected.extend_from_slice(&buffer[..n]),
                    }
                }
                return (collected, code);
            }
            None if Instant::now() >= deadline => {
                session.terminate();
                panic!(
                    "the TUI did not exit on {gesture}; relayed={}",
                    sample(&collected)
                );
            }
            None => {}
        }
        match session.output_available() {
            Some(0) | None => thread::sleep(Duration::from_millis(10)),
            Some(_) => match session.read_output(&mut buffer) {
                Ok(0) | Err(_) => thread::sleep(Duration::from_millis(10)),
                Ok(n) => collected.extend_from_slice(&buffer[..n]),
            },
        }
    }
}

fn wait_for_overlay_frame(session: &mut PtySession, relayed: &mut Vec<u8>, expected: &[&str]) {
    assert!(
        pump_until(session, relayed, Duration::from_secs(30), |bytes| {
            let screen = screen_view(bytes);
            expected.iter().all(|text| screen.contains(text))
        }),
        "missing {expected:?} in current screen:\n{}",
        screen_view(&*relayed)
    );
}

/// `/theme` enters its picker on the compiled rows, `j`/`k` move the focus,
/// Enter persists the focused row through `set_config_editor_value`, and Esc
/// writes `Theme picker dismissed` and returns to the prompt.
#[test]
fn overlay_theme_picker_moves_saves_and_escapes_to_the_main_view() {
    let (cwd, config) = trusted_tui_scratch("overlay-theme-picker");
    let config_file = config.join("config.json");
    let mut initial: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_file).unwrap()).unwrap();
    initial["theme"] = serde_json::json!("dark");
    std::fs::write(&config_file, initial.to_string()).unwrap();
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/theme\r")
        .expect("type the theme command");
    let opened = pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| {
            let text = screen_view(bytes);
            text.contains("Theme")
                && text.contains("Choose the text style")
                && text.contains("1. Dark mode")
                && text.contains("2. Light mode")
                && text.contains("Enter to select")
                && text.contains("Esc to cancel")
        },
    );
    assert!(
        opened,
        "theme picker initial page was not visible; screen:\n{}",
        screen_view(&relayed)
    );
    let frame = screen_view(&relayed);
    assert!(
        frame.contains("Dark mode") && frame.contains("✔"),
        "seeded dark theme was not marked: {frame}"
    );

    session.write_input(b"j").expect("move the focus down");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { focused_row_is(&screen_view(bytes), "❯ 2. Light mode") }
        ),
        "`j` did not move the focus to the second row; relayed={}",
        sample(&relayed)
    );
    session.write_input(b"k").expect("move the focus up");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { focused_row_is(&screen_view(bytes), "❯ 1. Dark mode ✔") }
        ),
        "`k` did not move the focus back to the committed dark row; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"j")
        .expect("move the focus down again");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { focused_row_is(&screen_view(bytes), "❯ 2. Light mode") }
        ),
        "the focus did not return to the second row; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"\r")
        .expect("Enter saves the focused theme");
    wait_for_overlay_frame(&mut session, &mut relayed, &["Theme set to light"]);
    session.write_input(b"/theme\r").expect("reopen the picker");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &["❯ 2. Light mode ✔", "Enter to select"],
    );
    session
        .write_input(b"\x1b")
        .expect("Esc closes the reopened picker");
    wait_for_overlay_frame(&mut session, &mut relayed, &["Theme picker dismissed"]);

    let (bytes, code) = quit_with_double_ctrl_c(&mut session, relayed);
    let text = screen_text(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
    assert!(
        text.contains("Theme picker dismissed"),
        "the Esc arm never reported the dismissal; relayed={}",
        sample(&bytes)
    );

    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(config.join("config.json")).expect("config.json is readable"),
    )
    .expect("the config stays valid JSON");
    assert_eq!(
        saved.get("theme").and_then(|theme| theme.as_str()),
        Some("light"),
        "Enter on the focused row must persist it; config={saved}"
    );
    assert!(
        saved.get("projects").is_some(),
        "the theme save must not drop unrelated config keys; config={saved}"
    );
}

/// `/hooks` with no hook file anywhere in the fixture renders the empty menu,
/// and Esc closes it with `Hooks dialog dismissed`.
#[test]
fn overlay_hooks_menu_reports_an_empty_configuration_and_escapes() {
    let (cwd, config) = trusted_tui_scratch("overlay-hooks-empty");
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/hooks\r")
        .expect("type the hooks command");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| {
                let text = screen_view(bytes);
                text.contains("0 hooks configured")
                    && text.contains("PreToolUse")
                    && text.contains("Enter to confirm")
            }
        ),
        "the /hooks empty menu never painted; relayed={}",
        sample(&relayed)
    );
    session.write_input(b"\r").expect("open the focused event");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &[
            "PreToolUse - Matchers",
            "No hooks configured for this event.",
        ],
    );
    session.write_input(b"\x1b").expect("back to events");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &["0 hooks configured", "Enter to confirm"],
    );
    session.write_input(b"\x1b").expect("dismiss hooks");
    wait_for_overlay_frame(&mut session, &mut relayed, &["Hooks dialog dismissed"]);

    let (bytes, code) = quit_with_double_ctrl_c(&mut session, relayed);
    let text = screen_text(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
    assert!(
        text.contains("No hooks configured for this event."),
        "the empty-config row never reached the console; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Hooks dialog dismissed"),
        "the Esc arm never reported the dismissal; relayed={}",
        sample(&bytes)
    );
}

/// `/hooks` over a real `.claude/hooks.json`: the row names the event, command
/// and argument count; Enter opens the detail view; Esc first returns to the
/// list (not out of the menu), and the second Esc closes the menu.
#[test]
fn overlay_hooks_menu_enters_details_and_escapes_back_to_the_list() {
    let (cwd, config) = trusted_tui_scratch("overlay-hooks-populated");
    let hooks = cwd.join(".claude");
    std::fs::create_dir_all(&hooks).expect("project hooks directory");
    std::fs::write(
        hooks.join("hooks.json"),
        serde_json::json!({
            "PreToolUse": {
                "command": "echo pty hook",
                "args": ["--flag"],
                "matcher": "Bash"
            }
        })
        .to_string(),
    )
    .expect("project hooks.json written");

    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/hooks\r")
        .expect("type the hooks command");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &["1 hook configured", "PreToolUse (1)"],
    );
    session.write_input(b"\r").expect("open the focused event");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &["PreToolUse - Matchers", "Bash · 1 hook"],
    );
    session.write_input(b"\r").expect("open the Bash matcher");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &["PreToolUse - Matcher: Bash", "pty hook"],
    );
    session
        .write_input(b"\r")
        .expect("open the hook detail page");
    wait_for_overlay_frame(
        &mut session,
        &mut relayed,
        &[
            "Hook details",
            "Event:",
            "PreToolUse",
            "Matcher:",
            "Bash",
            "Type:",
            "command",
            "Command:",
            "echo pty hook",
        ],
    );

    let mut after_esc = Vec::new();
    session
        .write_input(b"\x1b")
        .expect("Esc leaves hook detail");
    wait_for_overlay_frame(
        &mut session,
        &mut after_esc,
        &["PreToolUse - Matcher: Bash"],
    );
    session
        .write_input(b"\x1b")
        .expect("Esc leaves matcher hooks");
    wait_for_overlay_frame(&mut session, &mut after_esc, &["PreToolUse - Matchers"]);
    session
        .write_input(b"\x1b")
        .expect("Esc leaves matcher list");
    wait_for_overlay_frame(
        &mut session,
        &mut after_esc,
        &["1 hook configured", "PreToolUse (1)"],
    );
    session
        .write_input(b"\x1b")
        .expect("Esc closes the hooks dialog");
    wait_for_overlay_frame(&mut session, &mut after_esc, &["Hooks dialog dismissed"]);

    let (bytes, code) = quit_with_double_ctrl_c(&mut session, after_esc);
    let mut all = relayed.clone();
    all.extend_from_slice(&bytes);
    let text = screen_text(&all);
    assert_eq!(code, 0, "relayed={}", sample(&all));
    assert!(
        text.contains("Matcher: Bash"),
        "the detail view never reached the console; relayed={}",
        sample(&all)
    );
    assert!(
        text.contains("Hooks dialog dismissed"),
        "the Esc arm never closed the menu; relayed={}",
        sample(&all)
    );
}

/// `/permissions` exposes all buckets in a wide pane, offers rule creation
/// with no configured rules, and returns to the prompt on Escape.
#[test]
fn overlay_permissions_dialog_lists_the_rule_buckets_and_escapes() {
    let (cwd, config) = trusted_tui_scratch("overlay-permissions");
    let mut session = spawn_tui(&cwd, &config, &[], &[]);
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"/permissions\r")
        .expect("type the permissions command");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| {
                let text = screen_view(bytes);
                text.lines().any(|row| {
                    row.contains("Permissions:")
                        && ["Recently denied", "Allow", "Ask", "Deny", "Workspace"]
                            .iter()
                            .all(|tab| row.contains(tab))
                }) && text.contains("Add a new rule")
            }
        ),
        "the /permissions dialog never painted its buckets and empty state; relayed={}",
        sample(&relayed)
    );
    let frame = screen_view(&relayed);
    assert!(
        frame.contains("tab switch") && frame.contains("Esc cancel"),
        "the permissions footer never painted its tab and cancel hints; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"\x1b")
        .expect("Esc closes the permissions dialog");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_view(bytes).contains("Permissions dialog dismissed") }
        ),
        "Esc never closed the permissions dialog with its dismissal status; relayed={}",
        sample(&relayed)
    );

    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    let text = screen_text(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
    assert!(
        text.contains("Add a new rule"),
        "the empty bucket did not offer rule creation; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("Permissions dialog dismissed"),
        "the Esc arm never reported the dismissal; relayed={}",
        sample(&bytes)
    );
}

#[test]
fn responsive_permissions_dialog_keeps_complete_tab_names() {
    let (cwd, config) = trusted_tui_scratch("narrow-permissions-tabs");
    let size = PtySize::new(50, 12).unwrap();
    let mut session = spawn_tui_at(&cwd, &cwd, &config, &[], &[], size);
    let mut relayed = Vec::new();

    assert!(pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(30),
        |bytes| screen_view_at(bytes, size).contains(PROMPT_FOOTER)
    ));
    session.write_input(b"/permissions\r").unwrap();
    for tab in ["Allow", "Ask", "Deny", "Workspace", "Recently denied"] {
        let heading = format!("Permissions: {tab}  ←/→");
        assert!(
            pump_until(
                &mut session,
                &mut relayed,
                Duration::from_secs(10),
                |bytes| { screen_view_at(bytes, size).contains(&heading) }
            ),
            "{tab} was not visible: {}",
            screen_view_at(&relayed, size)
        );
        session.write_input(b"\x1b[C").unwrap();
    }
    session.write_input(b"\x1b").unwrap();
    assert!(pump_until(
        &mut session,
        &mut relayed,
        Duration::from_secs(10),
        |bytes| screen_view_at(bytes, size).contains("Permissions dialog dismissed")
    ));
    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
}

// ---------------------------------------------------------------------------
// 13. AskUserQuestion and MCP elicitation through the real console.
//
// Both dialogs already have unit tests over constructed `KeyEvent`s. What they
// cannot prove is that the shipped binary installs them on the live path and
// that a real console delivers the keys. These two cases do: a loopback
// Messages endpoint answers with a `tool_use`, the tool executes inline in the
// TUI, and the keystrokes typed into the pseudo-console are matched against
// what the dialog paints and what leaves on the next provider request.
// ---------------------------------------------------------------------------

/// A loopback Messages endpoint that answers each POST from a canned script and
/// hands every request body back in order. The bodies are the outbound half of
/// the assertion: the second request carries the tool's result, so an answer
/// that never reached the model is visible without reading client state.
struct ScriptedProvider {
    address: String,
    requests: mpsc::Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

struct ScriptedReply {
    status: &'static str,
    request_id: Option<&'static str>,
    body: serde_json::Value,
}

impl ScriptedReply {
    fn ok(body: serde_json::Value) -> Self {
        Self {
            status: "200 OK",
            request_id: None,
            body,
        }
    }
}

enum SseGate {
    Delta(String, mpsc::Sender<()>),
    ObserveSocket(mpsc::Sender<std::net::TcpStream>),
    Finish,
}

struct DelayedSseProvider {
    address: String,
    requests: mpsc::Receiver<Vec<u8>>,
    release_final: mpsc::Sender<SseGate>,
    first_chunk_sent: mpsc::Receiver<()>,
    server_error: mpsc::Receiver<String>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl DelayedSseProvider {
    fn start() -> Self {
        Self::with_chunks("首批流式正文", "；最终补全")
    }

    fn with_chunks(first_chunk: &str, last_chunk: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("SSE mock binds loopback");
        Self::on_listener(listener, first_chunk, last_chunk)
    }

    fn on_listener(listener: TcpListener, first_chunk: &str, last_chunk: &str) -> Self {
        let delta = |text: &str| {
            let event = serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": text},
            });
            format!("event: content_block_delta\ndata: {event}\n\n")
        };
        let first_delta = delta(first_chunk);
        let last_delta = delta(last_chunk);
        listener
            .set_nonblocking(true)
            .expect("SSE mock accepts without blocking");
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, requests) = mpsc::channel();
        let (release_final, release_rx) = mpsc::channel();
        let (first_tx, first_chunk_sent) = mpsc::channel();
        let (error_tx, server_error) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(45);
            let (mut socket, body) = loop {
                if thread_stop.load(Ordering::SeqCst) {
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = error_tx.send("timed out accepting SSE request".into());
                    return;
                }
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket
                            .set_nonblocking(false)
                            .expect("blocking request socket");
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        if let Some(body) = read_http_request(&mut socket) {
                            break (socket, body);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => {
                        let _ = error_tx.send(format!("accept failed: {error}"));
                        return;
                    }
                }
            };
            let _ = request_tx.send(body);
            let headers = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
            let first = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_screen_sse\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"scripted\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n"
            );
            for bytes in [headers.as_slice(), first.as_bytes(), first_delta.as_bytes()] {
                if let Err(error) = socket.write_all(bytes) {
                    let _ = error_tx.send(format!("writing first SSE batch failed: {error}"));
                    return;
                }
            }
            if let Err(error) = socket.flush() {
                let _ = error_tx.send(format!("flushing first SSE batch failed: {error}"));
                return;
            }
            let _ = first_tx.send(());
            loop {
                match release_rx.recv_timeout(Duration::from_secs(45)) {
                    Ok(SseGate::Finish) => break,
                    Ok(SseGate::ObserveSocket(observer)) => {
                        let _ = observer.send(socket.try_clone().unwrap());
                    }
                    Ok(SseGate::Delta(text, ack)) => {
                        if let Err(error) = socket
                            .write_all(delta(&text).as_bytes())
                            .and_then(|()| socket.flush())
                        {
                            let _ = error_tx
                                .send(format!("writing intermediate SSE batch failed: {error}"));
                            return;
                        }
                        let _ = ack.send(());
                    }
                    Err(error) => {
                        let _ = error_tx.send(format!("final SSE batch was not released: {error}"));
                        return;
                    }
                }
            }
            let final_events = concat!(
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":6}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            );
            if let Err(error) = socket
                .write_all(last_delta.as_bytes())
                .and_then(|()| socket.write_all(final_events.as_bytes()))
                .and_then(|()| socket.flush())
            {
                let _ = error_tx.send(format!("writing final SSE batch failed: {error}"));
            }
        });
        Self {
            address,
            requests,
            release_final,
            first_chunk_sent,
            server_error,
            stop,
            handle: Some(handle),
        }
    }

    fn send_delta(&self, text: &str) {
        let (ack, flushed) = mpsc::channel();
        self.release_final
            .send(SseGate::Delta(text.into(), ack))
            .unwrap();
        flushed
            .recv_timeout(Duration::from_secs(5))
            .expect("SSE delta flushed to client");
    }

    fn release_final(&self) {
        self.release_final
            .send(SseGate::Finish)
            .expect("SSE server is waiting for final-batch release");
    }

    fn assert_server_ok(&self) {
        if let Ok(error) = self.server_error.try_recv() {
            panic!("delayed SSE provider failed: {error}");
        }
    }
}

impl Drop for DelayedSseProvider {
    fn drop(&mut self) {
        // An early assertion must not strand the local server waiting for the
        // second half of the stream or for a client connection.
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.release_final.send(SseGate::Finish);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl ScriptedProvider {
    fn start(replies: Vec<serde_json::Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock binds an ephemeral port");
        Self::on_listener(listener, replies)
    }

    fn on_listener(listener: TcpListener, replies: Vec<serde_json::Value>) -> Self {
        Self::with_responses(
            listener,
            replies.into_iter().map(ScriptedReply::ok).collect(),
        )
    }

    fn with_responses(listener: TcpListener, replies: Vec<ScriptedReply>) -> Self {
        listener
            .set_nonblocking(true)
            .expect("the accept loop polls with a sleep");
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            let mut replies = replies.into_iter();
            while !thread_stop.load(Ordering::SeqCst) {
                let (mut socket, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                socket
                    .set_nonblocking(false)
                    .expect("an accepted socket can be made blocking");
                socket
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .expect("the mock sets a read timeout");
                let Some(body) = read_http_request(&mut socket) else {
                    continue;
                };
                let _ = sender.send(body);
                let reply = replies.next().unwrap_or_else(|| {
                    ScriptedReply::ok(assistant_text("scripted replies exhausted"))
                });
                let text = serde_json::to_vec(&reply.body).expect("a canned reply serializes");
                let _ = write!(socket, "HTTP/1.1 {}\r\n", reply.status);
                if let Some(id) = reply.request_id {
                    let _ = write!(socket, "request-id: {id}\r\n");
                }
                let _ = write!(
                    socket,
                    "content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    text.len()
                );
                let _ = socket.write_all(&text);
                let _ = socket.flush();
            }
        });
        Self {
            address,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// The next request body, in arrival order. The caller knows how many turns
    /// the script has, so no filtering is needed: suggestion traffic is switched
    /// off in these fixtures.
    fn next_request(
        &self,
        session: &mut PtySession,
        relayed: &mut Vec<u8>,
        phase: &str,
    ) -> Vec<u8> {
        let mut body = None;
        assert!(
            pump_until(session, relayed, Duration::from_secs(30), |_| {
                body = self.requests.try_recv().ok();
                body.is_some()
            }),
            "no provider request for {phase}; current screen:\n{}",
            screen_view(&*relayed)
        );
        body.expect("the received request body")
    }
}

impl Drop for ScriptedProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn assistant_text(text: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "msg_scripted_text",
        "type": "message",
        "role": "assistant",
        "model": "scripted",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 7, "output_tokens": 3}
    })
}

fn tool_use(id: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": format!("msg_{id}"),
        "type": "message",
        "role": "assistant",
        "model": "scripted",
        "content": [{"type": "tool_use", "id": id, "name": name, "input": input}],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 9, "output_tokens": 4}
    })
}

fn terminal_copy_receiver() -> (PathBuf, std::ffi::OsString) {
    let tools = scratch("terminal-copy-tools");
    let receipt = tools.join("selected.txt");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tmux_copy_recorder.rs");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let build = std::process::Command::new(rustc)
        .current_dir(&tools)
        .args(["--edition=2024", "-C", "debuginfo=0", "-o", "tmux.exe"])
        .arg(source)
        .env("TMP", &tools)
        .env("TEMP", &tools)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let old_path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&old_path)))
        .unwrap();
    (receipt, path)
}

fn open_transcript_for_mouse_copy(
    code: &str,
    size: PtySize,
) -> (PtySession, ResizeCapture, PathBuf) {
    let base_url = "http://127.0.0.1:9";
    let (cwd, config) = trusted_tui_scratch("transcript-mouse-copy");
    let (receipt, path) = terminal_copy_receiver();
    let id = "e1234567-0000-4000-8000-00000000000c";
    seed_native_session(
        &config,
        &cwd,
        id,
        "copy fixture",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": "saved question"},
            {"role": "assistant", "content": format!("```text\n{code}\n```")}
        ]),
    );
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", base_url],
        &[
            ("CODENESS_BASE_URL", base_url),
            ("ANTHROPIC_BASE_URL", base_url),
            ("CLAUDE_CODE_NO_FLICKER", "1"),
            ("CLAUDE_CODE_DISABLE_MOUSE", "0"),
            ("CLAUDE_CODE_DISABLE_MOUSE_CLICKS", "0"),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("SSH_CONNECTION", "isolated-copy-fixture"),
            ("TMUX", "isolated-copy-fixture"),
            ("PATH", path.to_str().unwrap()),
            ("CODENESS_TEST_COPY_RECEIPT", receipt.to_str().unwrap()),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "prompt before reading view", |view| {
        view.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    (session, capture, receipt)
}

#[test]
fn stats_models_remain_visible_when_the_terminal_is_narrowed() {
    let (cwd, config) = trusted_tui_scratch("stats-four-models");
    let logs = config.join("legacy/projects/fixture");
    std::fs::create_dir_all(&logs).unwrap();
    let models = [
        ("quartet-alpha", 401, 11),
        ("quartet-beta", 301, 12),
        ("quartet-gamma", 201, 13),
        ("quartet-delta", 101, 14),
    ];
    let timestamp = chrono::Utc::now().to_rfc3339();
    for (model, input, output) in models {
        let entry = serde_json::json!({"type":"assistant", "timestamp":timestamp,
            "message":{"role":"assistant", "model":model, "content":[],
            "usage":{"input_tokens":input, "output_tokens":output}}});
        std::fs::write(logs.join(format!("{model}.jsonl")), entry.to_string()).unwrap();
    }
    let size = PtySize::new(100, 36).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", "http://127.0.0.1:9"],
        &[],
        size,
    );
    let mut cap = ResizeCapture::new(size);
    cap.wait(&mut session, "initial composer", |view| {
        view.contains(PROMPT_FOOTER)
    });
    session.write_input(b"/stats\r").unwrap();
    cap.wait(&mut session, "native stats", |view| {
        view.contains("Rust sessions · All time")
    });
    session.write_input(b"sl").unwrap();
    let complete = |view: &str| {
        models.iter().all(|(name, input, output)| {
            view.contains(name) && view.contains(&format!("In: {input} · Out: {output}"))
        })
    };
    let wide = cap.wait(&mut session, "two-column model list", complete);
    assert!(
        wide.lines()
            .any(|row| row.contains("quartet-alpha") && row.contains("quartet-gamma"))
    );
    cap.resize(&mut session, PtySize::new(40, 36).unwrap());
    let narrow = cap.wait(&mut session, "four narrow-screen model entries", complete);
    assert!(
        !narrow
            .lines()
            .any(|row| row.contains("quartet-alpha") && row.contains("quartet-gamma"))
    );
    session.write_input(b"\x1b").unwrap();
    cap.wait(&mut session, "dismiss stats", |view| {
        view.contains("Stats dialog dismissed")
    });
    let (bytes, code) = quit_with_exit_command(&mut session, cap.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
}

#[test]
fn stats_ctrl_s_copies_the_selected_source_and_range_without_closing() {
    let (cwd, config) = trusted_tui_scratch("stats-copy");
    let (receipt, path) = terminal_copy_receiver();
    let log_dir = config.join("legacy/projects/example");
    std::fs::create_dir_all(&log_dir).unwrap();
    let model = "legacy-model-with-a-long-name-中文";
    let log = serde_json::json!({"type":"assistant", "timestamp":chrono::Utc::now().to_rfc3339(),
        "message":{"role":"assistant", "model":model, "content":[], "usage":{"input_tokens":12345,"output_tokens":7}}});
    std::fs::write(log_dir.join("historical.jsonl"), log.to_string()).unwrap();
    let size = PtySize::new(32, 26).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", "http://127.0.0.1:9"],
        &[
            ("SSH_CONNECTION", "isolated-copy-fixture"),
            ("TMUX", "isolated-copy-fixture"),
            ("PATH", path.to_str().unwrap()),
            ("CODENESS_TEST_COPY_RECEIPT", receipt.to_str().unwrap()),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "prompt before /stats", |view| {
        view.contains(PROMPT_FOOTER)
    });
    session.write_input(b"/stats\r").unwrap();
    capture.wait(
        &mut session,
        "native overview and usable shortcuts at 32 columns",
        |view| {
            [
                "Rust sessions · All time",
                "Sessions: 1",
                "s source",
                "Ctrl+S copy",
                "Esc back",
            ]
            .iter()
            .all(|label| view.contains(label))
        },
    );
    let copy = |session: &mut PtySession, capture: &mut ResizeCapture| {
        session.write_input(b"\x13").unwrap();
        assert!(
            pump_until(session, &mut capture.bytes, Duration::from_secs(5), |_| {
                receipt.is_file()
            }),
            "Ctrl+S did not deliver a report; screen:\n{}",
            screen_view_at(&capture.bytes, size)
        );
        let text = std::fs::read_to_string(&receipt).unwrap();
        std::fs::remove_file(&receipt).unwrap();
        text
    };
    let native = copy(&mut session, &mut capture);
    assert!(
        native.contains("Rust sessions · All time")
            && native.contains("Sessions: 1")
            && native.contains("Total tokens: 0 (input + output)")
            && !native.contains(model),
        "{native}"
    );
    session.write_input(b"sr").unwrap();
    capture.wait(&mut session, "legacy stats, last week", |view| {
        view.contains("Legacy logs · Last 7 days")
    });
    let legacy = copy(&mut session, &mut capture);
    assert!(
        legacy.contains("Legacy logs · Last 7 days")
            && legacy.contains("Total tokens: 12,352 (input + output)")
            && legacy.contains(&format!("{model}: In: 12,345 · Out: 7")),
        "{legacy}"
    );
    for text in [&native, &legacy] {
        assert!(
            !text.contains('\x1b') && !text.contains("to cancel") && !text.contains("to copy"),
            "{text:?}"
        );
    }
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "Esc from stats", |view| {
        view.contains("Stats dialog dismissed")
    });
    let (bytes, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
}

#[test]
fn transcript_mouse_copy_delivers_wrapped_code_to_the_terminal_receiver() {
    const CODE: &str = "    copy_anchor_0123456789_0123456789  \n    中文 copy_end!";
    let size = PtySize::new(32, 18).unwrap();
    let (mut session, mut capture, receipt) = open_transcript_for_mouse_copy(CODE, size);
    let view = capture.wait(&mut session, "wrapped code visible", |view| {
        view.contains("copy_anchor_") && view.contains("copy_end!")
    });
    let lines: Vec<_> = view.lines().collect();
    let first = lines
        .iter()
        .position(|row| row.contains("copy_anchor_"))
        .unwrap();
    let last = lines
        .iter()
        .position(|row| row.contains("copy_end!"))
        .unwrap();
    assert!(last >= first + 2, "{view}");
    let end_column: usize = lines[last]
        .split_once('!')
        .unwrap()
        .0
        .chars()
        .map(char_width)
        .sum::<usize>()
        + 1;
    let drag = format!(
        "\x1b[<0;3;{}M\x1b[<32;{end_column};{}M\x1b[<0;{end_column};{}m",
        first + 1,
        last + 1,
        last + 1
    );
    session.write_input(drag.as_bytes()).unwrap();
    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(10),
            |_| receipt.is_file()
        ),
        "copy receiver started={}, drag={drag:?}, screen:\n{}",
        receipt.with_extension("started").exists(),
        screen_view_at(&capture.bytes, size)
    );
    assert_eq!(std::fs::read(&receipt).unwrap(), CODE.as_bytes());
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "back to the prompt", |view| {
        view.contains(PROMPT_FOOTER)
    });
    let (bytes, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
}

#[test]
fn saved_long_prompt_expands_and_copies_its_hidden_middle_in_the_reading_view() {
    const HEAD: &str = "Saved question begins here";
    const TAIL: &str = "Saved question ends here";
    const BEGIN: &str = "BEGIN hidden excerpt";
    const END: &str = "END hidden excerpt!";
    let excerpt = format!("{BEGIN}\n    中段保留  两个空格  \n    {END}");
    let prompt = format!(
        "{HEAD}\n{}\n{excerpt}\n{}\n{TAIL}",
        "a".repeat(8_000),
        "z".repeat(2_600)
    );
    let (cwd, config) = trusted_tui_scratch("saved-long-question");
    let id = "e1234567-0000-4000-8000-000000000050";
    seed_native_session(
        &config,
        &cwd,
        id,
        "long question",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": prompt},
            {"role": "assistant", "content": "Saved answer"}
        ]),
    );
    let (receipt, path) = terminal_copy_receiver();
    let size = PtySize::new(160, 44).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", "http://127.0.0.1:9"],
        &[
            ("CLAUDE_CODE_NO_FLICKER", "1"),
            ("CLAUDE_CODE_DISABLE_MOUSE", "0"),
            ("CLAUDE_CODE_DISABLE_MOUSE_CLICKS", "0"),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("SSH_CONNECTION", "isolated-copy-fixture"),
            ("TMUX", "isolated-copy-fixture"),
            ("PATH", path.to_str().unwrap()),
            ("CODENESS_TEST_COPY_RECEIPT", receipt.to_str().unwrap()),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    let compact =
        |view: &str| view.contains("to show all") && view.contains(HEAD) && view.contains(TAIL);
    let check_preview = |view: &str| {
        let (_, body) = view.split_once(HEAD).unwrap();
        let (preview, _) = body.split_once(TAIL).unwrap();
        assert!(
            preview.contains('…') || preview.contains("hidden"),
            "missing omission indicator:\n{view}"
        );
        assert!(
            !preview.contains(BEGIN) && !preview.contains(END),
            "middle leaked into compact view:\n{view}"
        );
    };
    let preview = capture.wait(&mut session, "compact preview with both ends", compact);
    check_preview(&preview);

    session.write_input(b"\x05\x1b[1;5F").unwrap(); // Ctrl+E, Ctrl+End
    let expanded = capture.wait(&mut session, "expanded last page", |v| {
        v.contains("to collapse") && v.contains(TAIL)
    });
    let cell_of = |needle: &str| {
        expanded
            .lines()
            .enumerate()
            .find_map(|(y, row)| {
                let (prefix, _) = row.split_once(needle)?;
                Some((1 + prefix.chars().map(char_width).sum::<usize>(), y + 1))
            })
            .unwrap_or_else(|| panic!("expanded last page still missing {needle:?}:\n{expanded}"))
    };
    let (x1, y1) = cell_of(BEGIN);
    let (x2, y2) = cell_of(END);
    assert!(y2 > y1, "{expanded}");
    let x2 = x2 + END.chars().map(char_width).sum::<usize>() - 1;
    let drag = format!("\x1b[<0;{x1};{y1}M\x1b[<32;{x2};{y2}M\x1b[<0;{x2};{y2}m");
    session.write_input(drag.as_bytes()).unwrap();
    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(10),
            |_| receipt.is_file()
        ),
        "no terminal copy receipt for {drag:?}:\n{expanded}"
    );
    assert_eq!(std::fs::read(receipt).unwrap(), excerpt.as_bytes());

    session.write_input(b"\x05").unwrap();
    let folded = capture.wait(&mut session, "folded back to the preview", compact);
    check_preview(&folded);
    session.write_input(b"\x0f").unwrap();
    session.write_input(b"draft after fold").unwrap();
    capture.wait(&mut session, "editable composer after fold", |v| {
        composer_row(v, '❯', "draft after fold")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "draft cleared", |v| composer_row(v, '❯', ""));
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn retention_setting_controls_interactive_command_and_prompt_history() {
    const PROMPT: &str = "retention fixture prompt";
    const REPLY: &str = "retention fixture reply";
    for (days, tag) in [(0, "ephemeral-history"), (2, "persistent-history")] {
        let (cwd, config) = trusted_tui_scratch(tag);
        let history = config.join("history.jsonl");
        let old = "{\"project\":\"other\",\"display\":\"prior entry\",\"timestamp\":1}\n";
        std::fs::write(&history, old).unwrap();
        std::fs::write(
            config.join("settings.json"),
            serde_json::json!({"cleanupPeriodDays": days}).to_string(),
        )
        .unwrap();
        let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
        let size = PtySize::new(100, 30).unwrap();
        let mut session = spawn_tui_at(
            &cwd,
            &cwd,
            &config,
            &["--base-url", &provider.address],
            &[
                ("CODENESS_BASE_URL", &provider.address),
                ("ANTHROPIC_BASE_URL", &provider.address),
                ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ],
            size,
        );
        let mut capture = ResizeCapture::new(size);
        capture.wait(&mut session, "initial composer", |v| {
            v.contains(PROMPT_FOOTER)
        });
        session
            .write_input(format!("{PROMPT}\r").as_bytes())
            .unwrap();
        let request = provider.next_request(&mut session, &mut capture.bytes, "retention probe");
        assert_wire_user_turns(&request, &[PROMPT]);
        wait_for_multiline_reply(&mut session, &mut capture, REPLY);
        session.write_input(b"/cost\r").unwrap();
        capture.wait(&mut session, "local cost report", |v| {
            v.contains("Total cost:")
        });
        let (out, code) = quit_with_exit_command(&mut session, capture.bytes);
        assert_eq!(code, 0, "{}", sample(&out));
        let saved = std::fs::read_to_string(&history).unwrap();
        let db_path = config.join("command_history.db");
        if days == 0 {
            assert_eq!(saved, old);
            assert!(!db_path.exists());
        } else {
            assert!(saved.starts_with(old) && saved.contains(PROMPT));
            let db = rusqlite::Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM commands WHERE command='/cost'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
        assert_no_prompt_request(&provider, "after the local cost command");
    }
}

#[test]
fn history_only_reading_view_expands_only_cached_text_for_the_exact_project() {
    use sha2::{Digest, Sha256};
    const TEXT: &str = "[Pasted text #1 +3 lines]";
    const MISSING: &str = "[Pasted text #2]";
    const IMAGE: &str = "[Image #3]";
    const IMAGE_BODY: &str = "image-body-must-not-be-rendered";
    const FOREIGN: &str = "other-project-only-history";
    let (cwd, config) = trusted_tui_scratch("history-only-paste");
    let native_cwd = cwd.canonicalize().unwrap();
    let native_cwd = native_cwd.to_str().unwrap();
    let project = native_cwd.strip_prefix(r"\\?\").unwrap_or(native_cwd);
    let body = format!(
        "cache-body-start\n    中文缩进  保留\n{}\ncache-body-end",
        "x".repeat(1024)
    );
    let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    let cache_dir = config.join("paste-cache");
    std::fs::create_dir(&cache_dir).unwrap();
    let cache_file = cache_dir.join(format!("{}.txt", &hash[..16]));
    std::fs::write(&cache_file, body.as_bytes()).unwrap();
    let display = format!("inspect {TEXT}\nmissing {MISSING}\nimage {IMAGE}");
    let history = format!(
        "{}\n{}\n",
        serde_json::json!({"project": project, "timestamp": 1, "display": display, "pastedContents": {
            "1": {"id": 1, "type": "text", "contentHash": &hash[..16]},
            "2": {"id": 2, "type": "text", "contentHash": "cccccccccccccccc"},
            "3": {"id": 3, "type": "image", "content": IMAGE_BODY}
        }}),
        serde_json::json!({"project": format!("{project}-other"), "timestamp": 2, "display": FOREIGN})
    );
    let history_file = config.join("history.jsonl");
    std::fs::write(&history_file, history.as_bytes()).unwrap();

    let size = PtySize::new(110, 32).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", "http://127.0.0.1:9"],
        &[("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0")],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "new, empty composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    let compact = |v: &str| v.contains("to show all") && v.contains("image [Image #3]");
    let preview = capture.wait(&mut session, "compact history", compact);
    session.write_input(b"\x05").unwrap();
    let expanded = capture.wait(&mut session, "expanded history", |v| {
        v.contains("to collapse") && v.contains("image [Image #3]")
    });
    session.write_input(b"\x05").unwrap();
    let folded = capture.wait(&mut session, "compact history again", compact);
    session.write_input(b"\x0f").unwrap();
    session.write_input(b"editable draft").unwrap();
    capture.wait(&mut session, "editable composer", |v| {
        composer_row(v, '❯', "editable draft")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "draft cleared", |v| composer_row(v, '❯', ""));
    let (output, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));

    assert_eq!(std::fs::read(&history_file).unwrap(), history.as_bytes());
    assert_eq!(std::fs::read(&cache_file).unwrap(), body.as_bytes());
    assert_eq!(
        std::fs::read_dir(&cache_dir).unwrap().count(),
        1,
        "missing cache entry was created"
    );
    for view in [&preview, &expanded, &folded] {
        assert!(
            !view.contains(FOREIGN) && !view.contains(IMAGE_BODY),
            "{view}"
        );
        assert!(
            view.lines().any(|r| r == format!("  missing {MISSING}")),
            "{view}"
        );
        assert!(
            view.lines().any(|r| r == format!("  image {IMAGE}")),
            "{view}"
        );
    }
    for view in [&preview, &folded] {
        assert!(
            view.lines().any(|r| r == format!("❯ inspect {TEXT}")),
            "{view}"
        );
        assert!(
            !view.contains("cache-body-") && !view.contains("中文缩进"),
            "{view}"
        );
    }
    assert!(
        !expanded.contains(TEXT)
            && expanded.contains("❯ inspect cache-body-start\n      中文缩进  保留\n"),
        "expanded history must replace the available chip and retain its line break and indentation:\n{expanded}"
    );
    assert!(
        expanded.lines().any(|r| r == "  cache-body-end"),
        "{expanded}"
    );
}

#[test]
fn session_find_keeps_offscreen_code_hit_copyable_verbatim_after_resize() {
    const START: &str = "    COPY86";
    const QUERY: &str = "命中86";
    const END: &str = "END86!";
    let excerpt =
        format!("{START}  中文  =  {QUERY}  abcdefghijklmnopqrstuvwxyz  \n    终点  {END}");
    let mut lines: Vec<_> = (0..76).map(|n| format!("code row {n:02}")).collect();
    lines[49] = excerpt.clone();
    let provider = ScriptedProvider::start(vec![]);
    let (cwd, config) = trusted_tui_scratch("find-osc52-copy");
    let id = "e1234567-0000-4000-8000-000000000086";
    seed_native_session(
        &config,
        &cwd,
        id,
        "find and copy",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": "saved question"},
            {"role": "assistant", "content": format!("```text\n{}\n```", lines.join("\n"))},
        ]),
    );
    let size = PtySize::new(80, 22).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_NO_FLICKER", "1"),
            ("CLAUDE_CODE_DISABLE_MOUSE", "0"),
            ("CLAUDE_CODE_DISABLE_MOUSE_CLICKS", "0"),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("SSH_CONNECTION", "isolated-osc52-receiver"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "prompt before reading view", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "end of saved code", |v| {
        v.contains("code row 75")
    });
    session.write_input(b"\x1b[1;5H").unwrap(); // Ctrl+Home
    let top = capture.wait(&mut session, "first page before search", |v| {
        v.contains("saved question") && v.contains("code row 00")
    });
    assert!(
        !top.contains(START) && !top.contains(QUERY) && !top.contains(END),
        "{top}"
    );
    let footer = |v: &str, text: &str| v.lines().last().is_some_and(|r| r.contains(text));
    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "find bar before jump", |v| footer(v, "Find:"));
    session.write_input(QUERY.as_bytes()).unwrap();
    capture.wait(&mut session, "literal Chinese query", |v| {
        footer(v, &format!("Find: {QUERY}"))
    });
    session.write_input(b"\r").unwrap();
    capture.wait(
        &mut session,
        "offscreen target on one wide code line",
        |v| {
            footer(v, "1/1")
                && v.lines()
                    .any(|r| r.contains(START) && r.contains(QUERY) && r.contains("xyz"))
        },
    );
    capture.resize(&mut session, PtySize::new(32, 22).unwrap());
    let view = capture.wait(&mut session, "same hit after reflow", |v| {
        footer(v, "1/1")
            && v.lines()
                .any(|r| r.contains(START) && r.contains(QUERY) && !r.contains("xyz"))
            && v.lines().any(|r| r.trim_end().ends_with("xyz"))
            && v.contains(END)
    });
    let mut body = view.lines();
    body.next_back(); // Never use the find/result footer as a mouse target.
    let rows: Vec<_> = body.collect();
    let cell_of = |text: &str| {
        rows.iter()
            .enumerate()
            .find_map(|(y, line)| {
                let (prefix, _) = line.split_once(text)?;
                Some((1 + prefix.chars().map(char_width).sum::<usize>(), y + 1))
            })
            .unwrap_or_else(|| panic!("missing {text:?} in resized code:\n{view}"))
    };
    let (x1, y1) = cell_of(START);
    let (end_col, y2) = cell_of(END);
    assert!(
        y2 >= y1 + 2,
        "selection must span a soft and a hard line break:\n{view}"
    );
    let x2 = end_col + END.len() - 1; // END is ASCII, inclusive SGR mouse column.
    let drag = format!("\x1b[<0;{x1};{y1}M\x1b[<32;{x2};{y2}M\x1b[<0;{x2};{y2}m");
    let start = capture.bytes.len();
    session.write_input(drag.as_bytes()).unwrap();
    const HEADER: &[u8] = b"\x1b]52;c;";
    let mut copy = None;
    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(5),
            |all| {
                let bytes = &all[start..];
                let Some(pos) = bytes.windows(HEADER.len()).position(|w| w == HEADER) else {
                    return false;
                };
                assert!(
                    !bytes[..pos].ends_with(b"\x1bPtmux;\x1b") && !bytes[..pos].ends_with(b"\x1bP"),
                    "expected a direct OSC 52 frame"
                );
                let data = &bytes[pos + HEADER.len()..];
                let Some(end) = data.iter().position(|&c| c == 7 || c == 27) else {
                    return false;
                };
                if !data[end..].starts_with(b"\x07") && !data[end..].starts_with(b"\x1b\\") {
                    return false;
                }
                use base64::Engine as _;
                copy = Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(&data[..end])
                        .expect("OSC 52 base64"),
                );
                true
            }
        ),
        "no OSC 52 frame on the ConPTY pipe: {}",
        escape(&capture.bytes[start..])
    );
    assert_eq!(copy.unwrap(), excerpt.as_bytes());

    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "editing find again", |v| {
        v.lines().last().is_some_and(|line| line.trim() == "Find:")
    });
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "Esc leaves find editing in the reader", |v| {
        !footer(v, "Find:") && v.contains(START)
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "prompt restored", |v| {
        v.contains(PROMPT_FOOTER) && composer_row(v, '❯', "")
    });
    let (output, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after finding and copying saved code");
}

#[test]
fn session_find_starts_at_viewport_wraps_between_soft_wrapped_hits_and_preserves_draft() {
    const PRIOR: &str = "Read the saved record";
    const DRAFT: &str = "unsent find draft 85";
    const QUERY: &str = "Case qv蓝句";
    const FIRST: &str = "anchor-A-12345678";
    const SECOND: &str = "anchor-B-12345678";
    const PIVOT: &str = "between the two hits";
    let mut lines: Vec<_> = (0..90).map(|n| format!("record line {n:02}")).collect();
    lines[5] = format!("{FIRST} {QUERY}");
    lines[19] = PIVOT.into();
    lines[40] = "case qv蓝句".into();
    lines[65] = format!("{SECOND} {QUERY}");
    let answer = lines.join("\n");
    let (cwd, config) = trusted_tui_scratch("session-find-wrap");
    let id = "e1234567-0000-4000-8000-000000000085";
    let record = seed_native_session(
        &config,
        &cwd,
        id,
        "find fixture",
        None,
        10,
        10,
        serde_json::json!([
            {"role":"user", "content":PRIOR}, {"role":"assistant", "content":answer}
        ]),
    );
    let provider = ScriptedProvider::start(vec![]);
    let size = PtySize::new(80, 18).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "initial composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(&mut session, "draft before reading", |v| {
        composer_row(v, '❯', DRAFT)
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "last page of the session", |v| {
        v.contains("record line 89")
    });
    capture.resize(&mut session, PtySize::new(28, 18).unwrap());
    session.write_input(b"\x1b[1;5H").unwrap(); // Ctrl+Home
    let wrapped_at = |view: &str, anchor: &str| {
        let mut body = view.lines();
        body.next_back(); // Don't let a query shown in the footer count as a body hit.
        body.collect::<Vec<_>>().windows(2).any(|pair| {
            pair[0].contains(anchor)
                && pair[0].trim_end().ends_with("Case")
                && pair[1].trim() == "qv蓝句"
        })
    };
    capture.wait(
        &mut session,
        "top of narrow transcript with the phrase visibly wrapped",
        |v| v.contains(PRIOR) && wrapped_at(v, FIRST),
    );
    session.write_input(b"\x1b[6~\x1b[6~").unwrap(); // PageDown twice
    capture.wait(&mut session, "begin search between the hits", |v| {
        v.contains(PIVOT) && !v.contains(FIRST) && !v.contains(SECOND)
    });

    let footer = |v: &str, s: &str| v.lines().last().is_some_and(|line| line.contains(s));
    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "find input replaces reader footer", |v| {
        footer(v, "Find:")
    });
    session.write_input(QUERY.as_bytes()).unwrap();
    capture.wait(
        &mut session,
        "q/v and Chinese belong to the find input",
        |v| footer(v, &format!("Find: {QUERY}")),
    );
    session.write_input(b"\r").unwrap();
    let hit = |view: &str, position: &str, anchor: &str, other: &str| {
        footer(view, position) && !view.contains(other) && wrapped_at(view, anchor)
    };
    capture.wait(
        &mut session,
        "first submit finds the later hit from this viewport",
        |v| hit(v, "2/2", SECOND, FIRST),
    );
    for (key, index, here, away) in [
        (b'n', "1/2", FIRST, SECOND),
        (b'n', "2/2", SECOND, FIRST),
        (b'N', "1/2", FIRST, SECOND),
        (b'N', "2/2", SECOND, FIRST),
    ] {
        session.write_input(&[key]).unwrap();
        capture.wait(
            &mut session,
            "result counter and wrapped body follow the same hit",
            |v| hit(v, index, here, away),
        );
    }

    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "reopen find", |v| footer(v, "Find:"));
    session.write_input(b"NoSuchTerm85\r").unwrap();
    capture.wait(&mut session, "no match in this session", |v| {
        footer(v, "No matches")
    });
    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "start editing another find", |v| {
        footer(v, "Find:")
    });
    session.write_input(b"qv85").unwrap();
    capture.wait(&mut session, "uncommitted find text visible", |v| {
        footer(v, "Find:") && footer(v, "qv85")
    });
    session.write_input(b"\x1b").unwrap();
    capture.wait(
        &mut session,
        "Esc cancels editing without leaving transcript",
        |v| {
            v.lines().any(|r| transcript_range(r).is_some())
                && !footer(v, "qv85")
                && !composer_row(v, '❯', DRAFT)
        },
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "original draft restored", |v| {
        composer_row(v, '❯', DRAFT)
    });
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "draft remains editable", |v| {
        composer_row(v, '❯', "unsent find draft 85!")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "clear draft", |v| composer_row(v, '❯', ""));
    let (output, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after searching and exiting");
    assert_saved_turns(&record, &[("user", PRIOR), ("assistant", &answer)]);
}

#[test]
fn reading_view_keys_neither_edit_nor_submit_the_hidden_composer_draft() {
    const PRIOR: &str = "saved question for reader";
    const ANSWER: &str = "saved answer in reader";
    const DRAFT: &str = "private draft 52ad";
    const SUFFIX: &str = " explicit send 7bc1";
    const REPLY: &str = "local reply 63fa";
    let (cwd, config) = trusted_tui_scratch("reading-view-draft");
    let id = "e1234567-0000-4000-8000-000000000052";
    let mut answer = (0..32)
        .map(|n| format!("reader line {n:02}\n"))
        .collect::<String>();
    answer.push_str(ANSWER);
    let record = seed_native_session(
        &config,
        &cwd,
        id,
        "read-only transcript",
        None,
        10,
        10,
        serde_json::json!([
            {"role":"user", "content":PRIOR}, {"role":"assistant", "content":answer}
        ]),
    );
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let size = PtySize::new(100, 24).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed prompt", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(
        &mut session,
        "draft visible before opening transcript",
        |v| composer_row(v, '❯', DRAFT),
    );
    session.write_input(b"\x0f").unwrap();
    let compact = |v: &str| v.contains(ANSWER) && v.contains("to show all");
    let bottom = capture.wait(&mut session, "compact transcript", compact);
    let first_row = |view: &str| -> Option<usize> {
        view.lines()
            .find_map(|row| transcript_range(row).map(|r| r.0))
    };
    let last_page = first_row(&bottom).expect("transcript range");
    assert!(last_page > 1, "{bottom}");
    session.write_input(b"\x1b[A").unwrap();
    capture.wait(&mut session, "up arrow reads one line earlier", |v| {
        first_row(v) == Some(last_page - 1) && !v.contains(ANSWER)
    });
    session.write_input(b"\x1b[B").unwrap();
    capture.wait(&mut session, "down arrow restores the last line", |v| {
        first_row(v) == Some(last_page) && compact(v)
    });
    session.write_input(b"\x05").unwrap();
    capture.wait(&mut session, "expanded transcript", |v| {
        v.contains(ANSWER) && v.contains("to collapse")
    });
    session
        .write_input(b"\x1b[200~pasted52\x1b[201~xyz\x7f\r\x05")
        .unwrap();

    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(15),
            |bytes| {
                if let Ok(body) = provider.requests.try_recv() {
                    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let last = request["messages"].as_array().unwrap().last().unwrap();
                    let content = &last["content"];
                    let prompt = content.as_str().or_else(|| {
                        content.as_array()?.iter().find_map(|p| {
                            p["text"]
                                .as_str()
                                .filter(|s| !s.starts_with("<system-reminder>"))
                        })
                    });
                    panic!("received a provider POST before returning to the composer: {prompt:?}");
                }
                compact(&screen_view_at(bytes, size))
            }
        ),
        "did not fold back after reader input:\n{}",
        screen_view_at(&capture.bytes, size)
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(
        &mut session,
        "original draft visible after leaving the reader",
        |v| !v.contains("to show all") && composer_row(v, '❯', DRAFT),
    );
    session.write_input(SUFFIX.as_bytes()).unwrap();
    let explicit = format!("{DRAFT}{SUFFIX}");
    capture.wait(&mut session, "draft edited after return", |v| {
        composer_row(v, '❯', &explicit)
    });
    session.write_input(b"\r").unwrap();
    let first = provider.next_request(
        &mut session,
        &mut capture.bytes,
        "explicit send after reading",
    );
    assert_wire_user_turns(&first, &[PRIOR, &explicit]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after the explicit send and clean exit");
    assert_saved_turns(
        &record,
        &[
            ("user", PRIOR),
            ("assistant", &answer),
            ("user", &explicit),
            ("assistant", REPLY),
        ],
    );
}

#[test]
fn transcript_mouse_copy_keeps_the_offscreen_anchor_across_pages() {
    let size = PtySize::new(32, 18).unwrap();
    let mut rows: Vec<_> = (0..40).map(|n| format!("    row_{n:02} 中文!  ")).collect();
    rows[7].push_str("continued_after_soft_wrap");
    let code = rows.join("\n");
    let anchor = "row_03";
    let end = "row_37 中文!";
    let expected = &code[code.find(anchor).unwrap()..code.find(end).unwrap() + end.len()];
    let (mut session, mut capture, receipt) = open_transcript_for_mouse_copy(&code, size);

    // Mouse reports use one-based terminal cells, not bytes or frame-relative rows.
    let cell_of = |view: &str, marker: &str| {
        view.lines()
            .enumerate()
            .find_map(|(y, line)| {
                let (before, _) = line.split_once(marker)?;
                Some((1 + before.chars().map(char_width).sum::<usize>(), y + 1))
            })
            .unwrap_or_else(|| panic!("missing {marker:?}:\n{view}"))
    };
    session.write_input(b"\x1b[1;5H").unwrap(); // Ctrl+Home
    let top = capture.wait(&mut session, "first transcript page", |v| {
        v.contains(anchor) && v.contains("ctrl+o back")
    });
    assert!(!top.contains(end), "end already visible:\n{top}");
    let (x, y) = cell_of(&top, anchor);
    let (_, edge) = cell_of(&top, "ctrl+o back");
    let hold = format!("\x1b[<0;{x};{y}M\x1b[<32;{x};{edge}M");
    session.write_input(hold.as_bytes()).unwrap();

    // Wait for the last page, so a timer tick cannot move the release target.
    let bottom = capture.wait(
        &mut session,
        "held drag reached last transcript page",
        |v| !v.contains(anchor) && v.contains(end) && v.contains("row_39 中文!"),
    );
    let (start_x, end_y) = cell_of(&bottom, end);
    let end_x = start_x + end.chars().map(char_width).sum::<usize>() - 1;
    let release = format!("\x1b[<32;{end_x};{end_y}M\x1b[<0;{end_x};{end_y}m");
    session.write_input(release.as_bytes()).unwrap();
    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(10),
            |_| receipt.is_file()
        ),
        "no receipt; hold={hold:?}, release={release:?}\n{bottom}"
    );
    let actual = std::fs::read(&receipt).unwrap();
    assert_eq!(
        actual,
        expected.as_bytes(),
        "received {:?}\nfirst page:\n{top}\nlast page:\n{bottom}",
        String::from_utf8_lossy(&actual)
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "back to the prompt", |view| {
        view.contains(PROMPT_FOOTER)
    });
    let (bytes, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
}

#[test]
fn provider_denial_is_readable_and_not_sent_in_the_next_turn() {
    const DENIED: &str = "denied-turn-fixture-71";
    const FOLLOW_UP: &str = "fresh-turn-fixture-72";
    const REQUEST_ID: &str = "req-403-fixture-71";
    const PRIOR: &str = "accepted-answer-before-denial";
    const HINT: &str = "Check the provider credentials and model access";
    let (cwd, config) = trusted_tui_scratch("provider-denial");
    let id = "e1234567-0000-4000-8000-000000000071";
    seed_native_session(
        &config,
        &cwd,
        id,
        "denial recovery",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": "previous accepted question"},
            {"role": "assistant", "content": PRIOR}
        ]),
    );
    let provider = ScriptedProvider::with_responses(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        vec![
            ScriptedReply {
                status: "403 Forbidden",
                request_id: Some(REQUEST_ID),
                body: serde_json::json!({"type": "error", "error": {
                    "type": "permission_error", "message": "This model is not enabled for this account"
                }}),
            },
            ScriptedReply::ok(assistant_text("Successful answer after denial")),
        ],
    );
    let size = PtySize::default_size();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0")],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "ready for rejected turn", |view| {
        view.contains(PROMPT_FOOTER)
    });
    session
        .write_input(format!("{DENIED}\r").as_bytes())
        .unwrap();
    let diagnosis = |view: &str| {
        ["Request failed:", HINT, "HTTP 403", REQUEST_ID]
            .iter()
            .all(|part| view.contains(part))
    };
    capture.wait(&mut session, "actionable denial and live prompt", |view| {
        diagnosis(view) && view.contains(PROMPT_FOOTER)
    });
    let first: serde_json::Value =
        serde_json::from_slice(&provider.requests.try_recv().unwrap()).unwrap();
    assert!(first["messages"].to_string().contains(DENIED));

    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "denial retained in the transcript", |view| {
        diagnosis(view) && view.contains("Showing detailed transcript")
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "returned from the transcript", |view| {
        view.contains(PROMPT_FOOTER) && !view.contains("Showing detailed transcript")
    });
    session
        .write_input(format!("{FOLLOW_UP}\r").as_bytes())
        .unwrap();
    capture.wait(
        &mut session,
        "successful follow-up and live prompt",
        |view| view.contains("Successful answer after denial") && view.contains(PROMPT_FOOTER),
    );
    let next: serde_json::Value =
        serde_json::from_slice(&provider.requests.try_recv().unwrap()).unwrap();
    let sent = next["messages"].to_string();
    assert!(
        sent.contains(PRIOR) && sent.contains(FOLLOW_UP),
        "lost committed history or follow-up"
    );
    assert!(
        !sent.contains(DENIED) && !sent.contains(REQUEST_ID),
        "sent a failed turn or UI diagnostic to the model"
    );
    let (bytes, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&bytes));
    assert!(
        provider.requests.try_recv().is_err(),
        "unexpected extra provider request"
    );
}

#[test]
fn responsive_conversation_renders_markdown_and_restores_the_active_history() {
    let (cwd, config) = trusted_tui_scratch("responsive-conversation");
    let original = "e1234567-0000-4000-8000-000000000001";
    let selected = "e1234567-0000-4000-8000-000000000002";
    for (id, answer) in [(original, "First saved answer"), (selected, "已恢复的回答")] {
        seed_native_session(
            &config,
            &cwd,
            id,
            id,
            None,
            10,
            10,
            serde_json::json!([
                {"role": "user", "content": "Previously saved question"},
                {"role": "assistant", "content": answer},
            ]),
        );
    }
    let reply = concat!(
        "## 回答标题\n\n",
        "```text\n    保存代码缩进\n```\n\n",
        "对话完整显示。"
    );
    let provider = ScriptedProvider::start(vec![assistant_text(reply)]);
    let size = PtySize::new(46, 20).unwrap();
    let transcript_footer = "ctrl+o back · ctrl+e show all";
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", original, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut relayed = Vec::new();
    let wait_screen = |session: &mut PtySession, relayed: &mut Vec<u8>, expected: &[&str]| {
        assert!(
            pump_until(session, relayed, Duration::from_secs(20), |bytes| {
                let screen = screen_view_at(bytes, size);
                expected.iter().all(|text| screen.contains(text))
            }),
            "missing {expected:?} in terminal:\n{}",
            screen_view_at(&*relayed, size)
        );
    };

    wait_screen(&mut session, &mut relayed, &[PROMPT_FOOTER]);
    session.write_input(b"\x0f").unwrap();
    wait_screen(
        &mut session,
        &mut relayed,
        &["First saved answer", transcript_footer],
    );
    session.write_input(b"\x0f").unwrap();
    wait_screen(&mut session, &mut relayed, &[PROMPT_FOOTER]);

    session
        .write_input(format!("/resume {selected}\r").as_bytes())
        .unwrap();
    wait_screen(
        &mut session,
        &mut relayed,
        &["Resumed session:", PROMPT_FOOTER],
    );
    session.write_input(b"\x0f").unwrap();
    wait_screen(
        &mut session,
        &mut relayed,
        &["已恢复的回答", transcript_footer],
    );
    assert!(!screen_view_at(&relayed, size).contains("First saved answer"));
    session.write_input(b"\x0f").unwrap();
    wait_screen(&mut session, &mut relayed, &[PROMPT_FOOTER]);

    session
        .write_input(b"continue this conversation\r")
        .unwrap();
    let request = provider.next_request(&mut session, &mut relayed, "the resumed turn");
    let request = String::from_utf8(request).unwrap();
    assert!(request.contains("已恢复的回答") && !request.contains("First saved answer"));
    wait_screen(
        &mut session,
        &mut relayed,
        &["对话完整显示。", PROMPT_FOOTER],
    );
    let painted = screen_view_at(&relayed, size);
    assert!(
        painted.contains("回答标题") && painted.contains("    保存代码缩进"),
        "{painted}"
    );
    assert!(!painted.contains("```"), "{painted}");

    session.write_input(b"\x0f").unwrap();
    wait_screen(&mut session, &mut relayed, &[transcript_footer]);
    let transcript = screen_view_at(&relayed, size);
    assert!(
        transcript.contains("已恢复的回答") && transcript.contains("对话完整显示。"),
        "{transcript}"
    );
    session.write_input(b"\x0f").unwrap();
    wait_screen(&mut session, &mut relayed, &[PROMPT_FOOTER]);
    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
}

#[test]
fn live_and_frozen_fenced_code_keep_markdown_context_after_tail_eviction() {
    const QUESTION: &str = "stream the long fenced sample";
    const EARLY: &str = "```python\n    print(\"**EARLY97**\")";
    const HELD: &str = "    print(\"**HELD97**\")  # resize proof abcdefghijklmnopqrstuvwxyz";
    const CODE: &str = "    print(\"**CODE97**\")";
    const CLOSE: &str = "\n```\n\n**POST97**";
    const FINAL: &str = "\n\nDONE97";
    let filler = (0..256)
        .map(|i| format!("\n    value_{i:03} = '0123456789abcdefghijklmnopqrstuvwxyz'"))
        .collect::<String>();
    assert!(filler.len() > 8192);
    let growth = format!(
        "{filler}\n    a = 1\n    b = 2\n    c = 3\n    d = 4\n{HELD}{}\n    pass  # tail\n{CODE}",
        // Keep the frozen marker above the live tail's current row budget.
        (0..8)
            .map(|n| format!("\n    gap_{n} = {n}"))
            .collect::<String>()
    );
    let expected = format!("{EARLY}{growth}{CLOSE}{FINAL}");
    let (cwd, config) = trusted_tui_scratch("fence-tail-eviction");
    let id = "e1234567-0000-4000-8000-000000000097";
    let record = config.join("data/sessions").join(format!("{id}.json"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let sse = DelayedSseProvider::on_listener(listener.try_clone().unwrap(), EARLY, FINAL);
    let size = PtySize::new(80, 24).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--session-id", id, "--base-url", &sse.address],
        &[
            ("CODENESS_BASE_URL", &sse.address),
            ("ANTHROPIC_BASE_URL", &sse.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("FORCE_COLOR", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "initial composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session
        .write_input(format!("{QUESTION}\r").as_bytes())
        .unwrap();
    let early = capture.wait(&mut session, "opened code fence", |v| v.contains("EARLY97"));
    assert!(
        early.lines().any(|r| r == "● ┌─ python")
            && early.lines().any(|r| r == "      print(\"**EARLY97**\")▌"),
        "{early}"
    );
    assert_wire_user_turns(
        &sse.requests.recv_timeout(Duration::from_secs(2)).unwrap(),
        &[QUESTION],
    );
    let extra = ScriptedProvider::on_listener(listener, vec![]);
    sse.send_delta(&growth);
    let live = capture.wait(&mut session, "tail after opening fence evicted", |v| {
        v.contains("CODE97")
    });
    session.write_input(b"\x1b[5~").unwrap();
    let held = capture.wait(&mut session, "previous code line in frozen review", |v| {
        v.contains("HELD97") && !v.contains("CODE97")
    });
    capture.resize(&mut session, PtySize::new(42, 20).unwrap());
    let narrow = capture.wait(&mut session, "frozen marker after real reflow", |v| {
        v.lines()
            .any(|r| r.contains("HELD97") && !r.contains("xyz"))
            && !v.contains("CODE97")
    });
    session.write_input(&b"\x1b[6~".repeat(3)).unwrap();
    let resumed = capture.wait(&mut session, "PgDn back to live code tail", |v| {
        v.contains("CODE97") && !v.contains("HELD97")
    });
    sse.send_delta(CLOSE);
    let post = capture.wait(&mut session, "normal prose after closing fence", |v| {
        v.contains("POST97")
    });

    let marked = |v: &str, tag: &str| v.lines().find(|r| r.contains(tag)).unwrap().to_owned();
    let code_row = format!("  {CODE}");
    assert_eq!(
        [
            marked(&live, "CODE97"),
            marked(&held, "HELD97"),
            marked(&resumed, "CODE97"),
            marked(&post, "POST97")
        ],
        [
            format!("{code_row}▌"),
            format!("  {HELD}"),
            format!("{code_row}▌"),
            "  POST97▌".into()
        ],
        "captured before final SSE release"
    );
    assert!(
        marked(&narrow, "HELD97").starts_with("      print(\"**HELD97**\")"),
        "{narrow}"
    );
    assert_no_prompt_request(&extra, "before final release");
    sse.release_final();
    capture.wait(&mut session, "finished answer and idle composer", |v| {
        v.contains("DONE97") && v.contains(PROMPT_FOOTER) && !v.contains('▌')
    });
    session.write_input(b"\x0f").unwrap();
    let transcript = capture.wait(&mut session, "committed transcript tail", |v| {
        v.contains("ctrl+o") && v.contains("DONE97") && v.contains("POST97")
    });
    assert_eq!(marked(&transcript, "CODE97"), code_row);
    assert_eq!(marked(&transcript, "POST97"), "  POST97");
    assert!(
        marked(&transcript, "HELD97").starts_with("      print(\"**HELD97**\")"),
        "{transcript}"
    );
    session.write_input(b"\x1b[1;5H").unwrap();
    capture.wait(
        &mut session,
        "transcript includes original fence opening",
        |v| {
            v.lines().any(|r| r == "● ┌─ python")
                && v.lines().any(|r| r == "      print(\"**EARLY97**\")")
                && v.contains("ctrl+o")
        },
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "idle after reader", |v| {
        v.contains(PROMPT_FOOTER)
    });
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    sse.assert_server_ok();
    assert_no_prompt_request(&extra, "after clean exit");
    assert_saved_turns(&record, &[("user", QUESTION), ("assistant", &expected)]);
}

#[test]
fn resized_pinned_live_review_cancels_without_sending_the_busy_draft() {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};

    const FIRST: &str = "start stream 92cd";
    const DRAFT: &str = "unsent note 92cd";
    const NEXT: &str = "explicit next turn 92ef";
    const REPLY: &str = "follow-up accepted 92ef";
    const NEVER: &str = "unreleased SSE end 92cd";
    let (cwd, config) = trusted_tui_scratch("live-review-resize-cancel");
    let id = "e1234567-0000-4000-8000-000000000092";
    let record = config.join("data/sessions").join(format!("{id}.json"));
    let lines: Vec<_> = (1..=36)
        .map(|n| format!("frozen-{n:02} amber birch cedar maple willow end-{n:02}"))
        .collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = DelayedSseProvider::on_listener(listener.try_clone().unwrap(), &lines[0], NEVER);
    let size = PtySize::new(80, 24).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &stream.address, "--session-id", id],
        &[
            ("CODENESS_BASE_URL", &stream.address),
            ("ANTHROPIC_BASE_URL", &stream.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "initial composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session
        .write_input(format!("{FIRST}\r").as_bytes())
        .unwrap();
    capture.wait(&mut session, "first partial assistant text", |v| {
        v.contains(&lines[0])
    });
    assert_wire_user_turns(&stream.requests.try_recv().unwrap(), &[FIRST]);
    let next = ScriptedProvider::on_listener(listener, vec![assistant_text(REPLY)]);
    stream.send_delta(&format!("\n{}", lines[1..].join("\n")));
    let numbered = |v: &str| -> Vec<usize> {
        v.lines()
            .filter_map(|row| {
                let label = row
                    .trim()
                    .trim_start_matches("● ")
                    .split_whitespace()
                    .next()?;
                label.strip_prefix("frozen-")?.parse().ok()
            })
            .collect()
    };
    let bottom = capture.wait(&mut session, "partial stream at tail", |v| {
        numbered(v).contains(&36)
    });
    let tail_top = numbered(&bottom)[0];
    session.write_input(b"\x1b[5~").unwrap();
    let page = capture.wait(&mut session, "pinned numbered page before resize", |v| {
        numbered(v).first().is_some_and(|n| *n < tail_top) && !numbered(v).contains(&36)
    });
    let anchor = numbered(&page)[0];
    let pinned = |v: &str| {
        let rows = numbered(v);
        rows.first() == Some(&anchor)
            && !rows.contains(&36)
            && rows.windows(2).all(|w| w[0] + 1 == w[1])
    };
    capture.resize(&mut session, PtySize::new(42, 18).unwrap());
    session.write_input(DRAFT.as_bytes()).unwrap();
    let resized = capture.wait(
        &mut session,
        "same review anchor and a single busy draft after resize",
        |v| {
            pinned(v)
                && !v.contains(&lines[anchor - 1])
                && composer_row(v, '❯', DRAFT)
                && v.matches(DRAFT).count() == 1
        },
    );
    for n in numbered(&resized) {
        assert_eq!(
            resized.matches(&format!("frozen-{n:02}")).count(),
            1,
            "duplicate anchor after resize:\n{resized}"
        );
    }
    assert_no_prompt_request(&next, "while reading and drafting");
    let (observe, socket) = mpsc::channel();
    stream
        .release_final
        .send(SseGate::ObserveSocket(observe))
        .unwrap();
    let mut socket = socket.recv_timeout(Duration::from_secs(3)).unwrap();
    session.write_input(b"\x03").unwrap();
    capture.wait(
        &mut session,
        "keyboard cancellation returns exactly the unsent draft",
        |v| {
            v.contains("Request cancelled by user")
                && composer_row(v, '❯', DRAFT)
                && v.matches(DRAFT).count() == 1
        },
    );
    // A cancelled blocking reader can still be parked on response.read(). A
    // comment wakes it without completing the response or adding assistant text.
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    if let Err(e) = socket.write_all(b": probe after cancel\n\n") {
        assert!(
            matches!(e.kind(), ConnectionReset | ConnectionAborted | BrokenPipe),
            "heartbeat: {e}"
        );
    } else {
        match socket.peek(&mut [0; 1]) {
            Ok(0) => {}
            Err(e) if matches!(e.kind(), ConnectionReset | ConnectionAborted) => {}
            other => panic!(
                "client did not close the uncompleted SSE request after cancelling: {other:?}"
            ),
        }
    }
    assert_no_prompt_request(&next, "after cancellation but before explicit send");
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "edit the restored draft", |v| {
        composer_row(v, '❯', &format!("{DRAFT}!"))
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "discard edited draft", |v| {
        composer_row(v, '❯', "")
    });
    session.write_input(format!("{NEXT}\r").as_bytes()).unwrap();
    let follow = next.next_request(
        &mut session,
        &mut capture.bytes,
        "explicit request after cancelling pinned review",
    );
    let req: serde_json::Value = serde_json::from_slice(&follow).unwrap();
    let messages = req["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    let user_text: Vec<_> = match &last["content"] {
        serde_json::Value::String(text) => vec![text.as_str()],
        blocks => blocks
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| p["text"].as_str())
            .filter(|s| !s.starts_with("<system-reminder>"))
            .collect(),
    };
    // The API can merge the interruption marker and the next prompt into
    // one user message. It must not merge any of the unsubmitted busy draft.
    assert!(
        user_text == [NEXT] || user_text == ["[Request interrupted by user]\n", NEXT],
        "unexpected follow-up text: {user_text:?}"
    );
    assert!(!req["messages"].to_string().contains(DRAFT));
    capture.wait(&mut session, "normal reply and empty idle composer", |v| {
        v.contains(REPLY) && composer_row(v, '❯', "")
    });
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    assert_no_prompt_request(&next, "after successful follow-up and exit");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let turns = saved["messages"].as_array().unwrap();
    assert!(turns.ends_with(&[
        serde_json::json!({"role":"user", "content":NEXT}),
        serde_json::json!({"role":"assistant", "content":REPLY})
    ]));
    assert!(
        !saved["messages"].to_string().contains(DRAFT)
            && !saved["messages"].to_string().contains(NEVER)
    );
}

#[test]
fn live_review_pages_through_staged_sse_at_80_columns() {
    assert_live_review("review-wide", PtySize::new(80, 24).unwrap());
}

#[test]
fn live_review_pages_through_staged_sse_at_42_columns() {
    assert_live_review("review-narrow", PtySize::new(42, 14).unwrap());
}

fn assert_live_review(tag: &str, size: PtySize) {
    const QUESTION: &str = "stream numbered review fixture";
    const DRAFT: &str = "unsent review draft";
    const FINAL: &str = "\nreview-fixture-complete";
    const UP: &[u8] = b"\x1b[5~";
    const DOWN: &[u8] = b"\x1b[6~";
    let (cwd, config) = trusted_tui_scratch(tag);
    let id = "e1234567-0000-4000-8000-000000000091";
    let record = config.join("data/sessions").join(format!("{id}.json"));
    let first = "row-01-live";
    let opening = (2..=32)
        .map(|i| format!("\nrow-{i:02}-live"))
        .collect::<String>();
    let latest = "newest-live-anchor";
    let growth = format!(
        "{}\n{latest}",
        (0..180)
            .map(|i| format!("\nextra-{i:03} {}", "新".repeat(14)))
            .collect::<String>()
    );
    assert!(growth.len() > 8192);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let provider = DelayedSseProvider::on_listener(listener.try_clone().unwrap(), first, FINAL);
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address, "--session-id", id],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "initial composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session
        .write_input(format!("{QUESTION}\r").as_bytes())
        .unwrap();
    let body = |v: &str| -> Vec<usize> {
        v.lines()
            .filter_map(|row| {
                let text = row.trim().trim_end_matches('▌').trim_start_matches("● ");
                text.strip_prefix("row-")?
                    .strip_suffix("-live")?
                    .parse()
                    .ok()
            })
            .collect()
    };
    capture.wait(&mut session, "first delta on screen", |v| body(v) == [1]);
    assert_wire_user_turns(
        &provider
            .requests
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        &[QUESTION],
    );
    let extra = ScriptedProvider::on_listener(listener, vec![]);
    provider.send_delta(&opening);
    let tail = capture.wait(&mut session, "live tail displaced the opening line", |v| {
        body(v).contains(&32) && !body(v).contains(&1)
    });
    let tail_top = body(&tail)[0];
    session.write_input(UP).unwrap();
    let moved = capture.wait(
        &mut session,
        "PgUp reveals older assistant text while final SSE is held",
        |v| body(v).first().is_some_and(|n| *n < tail_top),
    );
    let mut top = body(&moved)[0];
    while top > 1 {
        session.write_input(UP).unwrap();
        top = body(
            &capture.wait(&mut session, "PgUp reaches an earlier numbered row", |v| {
                body(v).first().is_some_and(|n| *n < top)
            }),
        )[0];
    }
    session.write_input(DOWN).unwrap();
    let next_page = capture.wait(
        &mut session,
        "measure one page from the top before growth",
        |v| body(v).first().is_some_and(|n| (2..32).contains(n)),
    );
    let next_top = body(&next_page)[0];
    session.write_input(UP).unwrap();
    capture.wait(&mut session, "pin the opening again", |v| {
        body(v).first() == Some(&1)
    });
    assert_no_prompt_request(&extra, "while reviewing first line");
    provider.send_delta(&growth);
    // The socket flush is a server fence. The next visible page change is
    // the keyboard fence: the same step must land on the same body row.
    session.write_input(DOWN).unwrap();
    capture.wait(
        &mut session,
        "PgDn from the pinned position after 8 KiB of growth",
        |v| body(v).first() == Some(&next_top) && !v.contains(latest),
    );
    session.write_input(UP).unwrap();
    capture.wait(
        &mut session,
        "PgUp restores the same first line after growth",
        |v| body(v).first() == Some(&1),
    );
    // All rows fit at either width; even a one-row page reaches the end.
    session.write_input(&DOWN.repeat(32 + 180 + 2)).unwrap();
    capture.wait(
        &mut session,
        "PgDn restores the actual latest body row",
        |v| {
            v.lines().any(|r| r.trim() == format!("{latest}▌"))
                && v.matches(latest).count() == 1
                && !body(v).contains(&1)
        },
    );
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(
        &mut session,
        "only explicitly typed text entered the busy draft",
        |v| composer_row(v, '❯', DRAFT),
    );
    assert_no_prompt_request(&extra, "before SSE completion");
    provider.release_final();
    capture.wait(
        &mut session,
        "completed reply and original unsent draft",
        |v| {
            composer_row(v, '❯', DRAFT)
                && v.contains(FINAL.trim_start())
                && v.contains("F1 for shortcuts")
                && !v.contains('▌')
        },
    );
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "returned draft is editable", |v| {
        composer_row(v, '❯', "unsent review draft!")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "clear without submitting", |v| {
        composer_row(v, '❯', "")
    });
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    provider.assert_server_ok();
    assert_no_prompt_request(&extra, "after clean exit");
    assert_saved_turns(
        &record,
        &[
            ("user", QUESTION),
            ("assistant", &format!("{first}{opening}{growth}{FINAL}")),
        ],
    );
}

/// Observe the first half of a delayed loopback SSE response in the live
/// ConPTY screen before allowing the server to finish. The final transcript
/// must contain each chunk exactly once, regardless of renderer repaint bytes.
#[test]
fn delayed_sse_text_is_visible_before_completion_and_saved_once() {
    const FIRST: &str = "首批流式正文";
    const LAST: &str = "最终补全";
    let (cwd, config) = trusted_tui_scratch("delayed-sse-screen");
    let provider = DelayedSseProvider::start();
    let address = provider.address.clone();
    let env = [
        ("CODENESS_BASE_URL", address.as_str()),
        ("ANTHROPIC_BASE_URL", address.as_str()),
        ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
    ];
    let id = "e1234567-0000-4000-8000-000000000003";
    let record = config
        .join("data")
        .join("sessions")
        .join(format!("{id}.json"));
    let mut session = spawn_tui(
        &cwd,
        &config,
        &["--base-url", &address, "--session-id", id],
        &env,
    );
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes).contains(PROMPT_FOOTER),
        ),
        "the delayed SSE fixture never reached the prompt; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"stream the answer in two batches\r")
        .expect("submit the delayed SSE prompt");
    let mut request = None;
    assert!(
        pump_until(&mut session, &mut relayed, Duration::from_secs(30), |_| {
            request = provider.requests.try_recv().ok();
            request.is_some()
        },),
        "the delayed SSE request never reached the loopback provider; screen:\n{}",
        screen_view(&relayed)
    );
    assert!(
        String::from_utf8_lossy(request.as_deref().unwrap())
            .contains("stream the answer in two batches"),
        "the provider received an unexpected prompt"
    );
    provider
        .first_chunk_sent
        .recv_timeout(Duration::from_secs(10))
        .expect("the SSE server must flush its first batch");

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(20),
            |bytes| {
                let screen = screen_view(bytes);
                screen.contains(FIRST) && !screen.contains(LAST)
            },
        ),
        "the first SSE batch was not visible before the server released the final batch; screen:\n{}",
        screen_view(&relayed)
    );
    provider.assert_server_ok();
    provider.release_final();

    // The provider's final delta can still be painted by the live band. Wait
    // for the committed assistant turn before sending the idle Ctrl+O gesture.
    let final_answer = format!("{FIRST}；{LAST}");
    assert!(
        pump_until(&mut session, &mut relayed, Duration::from_secs(30), |_| {
            std::fs::read(&record)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|saved| {
                    saved["messages"].as_array().map(|messages| {
                        messages.iter().any(|message| {
                            message["role"] == "assistant"
                                && message["content"].as_str() == Some(final_answer.as_str())
                        })
                    })
                })
                .unwrap_or(false)
        }),
        "no completed SSE answer in {}; screen:\n{}",
        record.display(),
        screen_view(&relayed)
    );

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| {
                let screen = screen_view(bytes);
                screen.contains(&final_answer) && screen.contains(PROMPT_FOOTER)
            },
        ),
        "the completed SSE answer never returned to the prompt; screen:\n{}",
        screen_view(&relayed)
    );

    // A draft typed after completion proves this is a fresh composer frame.
    // Inspect the terminal grid, since a raw capture includes normal repaints.
    let draft = "idle edit";
    session.write_input(draft.as_bytes()).unwrap();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(20),
            |bytes| {
                let view = screen_view(bytes);
                composer_row(&view, '❯', draft)
            }
        ),
        "the idle composer did not accept the draft:\n{}",
        screen_view(&relayed)
    );
    let idle = screen_view(&relayed);
    assert_eq!(
        idle.matches("stream the answer in two batches").count(),
        1,
        "{idle}"
    );
    assert_eq!(idle.matches(FIRST).count(), 1, "{idle}");
    assert_eq!(idle.matches(LAST).count(), 1, "{idle}");

    session.write_input(b"\x15").expect("clear the idle draft");
    session
        .write_input(b"\x0f")
        .expect("open the completed turn transcript");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(20),
            |bytes| screen_text(bytes).contains("Showing detailed transcript"),
        ),
        "the completed turn transcript did not open; screen:\n{}",
        screen_view(&relayed)
    );
    let transcript = screen_view(&relayed);
    let rows: Vec<_> = transcript.lines().collect();
    let footer = rows
        .iter()
        .position(|row| row.contains("Showing detailed transcript"))
        .expect("transcript footer is visible");
    // ConPTY can retain the preceding inline answer above the transcript frame.
    let header = rows[..footer]
        .iter()
        .rposition(|row| row.contains("rows ") && row.contains(" of "))
        .unwrap_or_else(|| panic!("transcript row range is missing:\n{transcript}"));
    let messages = rows[header + 1..footer].join("\n");
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).expect("saved session")).unwrap();
    let assistants: Vec<_> = saved["messages"]
        .as_array()
        .expect("saved messages")
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| message["content"].as_str().expect("assistant text"))
        .collect();
    assert_eq!(assistants, [final_answer.as_str()]);
    assert!(
        messages.contains(FIRST) && messages.contains(LAST),
        "{transcript}"
    );
    assert_eq!(
        messages.matches(FIRST).count(),
        1,
        "the first chunk should occur once in transcript rows, irrespective of raw redraws:\n{transcript}"
    );
    assert_eq!(
        messages.matches(LAST).count(),
        1,
        "the final chunk should occur once in transcript rows:\n{transcript}"
    );
    provider.assert_server_ok();
    session
        .write_input(b"\x0f")
        .expect("close the transcript and return to the prompt");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(20),
            |bytes| screen_view(bytes).contains(PROMPT_FOOTER),
        ),
        "the prompt did not return after closing the transcript; screen:\n{}",
        screen_view(&relayed)
    );
    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
}

#[test]
fn legacy_resume_preview_preserves_literal_xml_and_only_visible_main_chain_text() {
    use serde_json::json;
    const TITLE: &str = "legacy preview sample 108";
    const ANSWER: &str = "<command-name>/DOC108</command-name> is documentation, not a command.";
    const BODY: &str = "Show <entry>ON_108</entry> intact.";
    let (cwd, config) = trusted_tui_scratch("legacy-xml-preview");
    let id = "e1234567-0000-4000-8000-000000000108";
    let source = seed_legacy_transcript(&config, &cwd, id, TITLE, ANSWER);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap();
    let mut parent = "pty-legacy-assistant".to_owned();
    for (i, (role, content, meta)) in [
        ("user", json!([{"type":"text","text":"<ide_selection>IDE_SECRET_108"},
            {"type":"text","text":format!(" across blocks</ide_selection>\n{BODY}")}]), false),
        ("user", json!("META_SECRET_108"), true),
        ("assistant", json!([{"type":"tool_use", "id":"read-108", "name":"Read", "input":{"file_path":"sample108.png"}}]), false),
        ("user", json!([{"type":"tool_result", "tool_use_id":"read-108", "content":"TOOL_SECRET_108"},
            {"type":"text","text":"RESULT_SIBLING_108"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2UxMDg="}}]), false),
        ("assistant", json!([{"type":"text", "text":"Saved answer 108"}]), false),
        ("user", json!([{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"bWVkaWEtMTA4"}}]), false),
        ("user", json!("<local-command-caveat>COMMAND_CAVEAT_108</local-command-caveat>"), true),
        ("user", json!("<command-name>/cost</command-name>\n<command-message>cost</command-message>\n<command-args></command-args>"), false),
        ("user", json!("<local-command-stdout>Saved cost: $0.0108</local-command-stdout>"), false),
    ].into_iter().enumerate() {
        let uuid = format!("pty-legacy-108-{i}");
        writeln!(file, "{}", json!({"type":role,"uuid":uuid,"parentUuid":parent,"sessionId":id,
            "timestamp":format!("2026-01-02T03:04:{:02}.000Z", i+7),"cwd":cwd.to_string_lossy(),
            "isMeta":meta,"message":{"role":role,"content":content}})).unwrap();
        parent = uuid;
    }
    drop(file);
    let original = std::fs::read(&source).unwrap();
    let provider = ScriptedProvider::start(vec![]);
    let size = PtySize::new(110, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("FORCE_COLOR", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "new composer", |v| v.contains(PROMPT_FOOTER));
    session.write_input(b"/resume\r").unwrap();
    let selected = |v: &str| {
        v.contains("Ctrl+R to rename") && v.lines().any(|r| r.trim() == format!("❯ {TITLE}"))
    };
    capture.wait(&mut session, "selected legacy row", selected);
    let native_dir = config.join("data/sessions");
    let native_files = || -> std::collections::BTreeSet<_> {
        if !native_dir.exists() {
            return Default::default();
        }
        std::fs::read_dir(&native_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect()
    };
    let before = native_files();
    session.write_input(b"\x16").unwrap();
    let preview = capture.wait(&mut session, "legacy Ctrl+V preview", |v| {
        v.contains("Enter to resume")
    });
    assert_eq!(std::fs::read(&source).unwrap(), original);
    assert_eq!(native_files(), before, "preview imported a session");
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "Esc returns to legacy list", selected);
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "Esc returns to composer", |v| {
        !v.contains("Ctrl+R to rename") && composer_row(v, '❯', "")
    });
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    assert_eq!(std::fs::read(source).unwrap(), original);
    assert_eq!(native_files(), before);
    assert_no_prompt_request(
        &provider,
        "after previewing a legacy transcript without resuming",
    );

    let rows: Vec<_> = preview
        .lines()
        .filter(|&r| {
            r != "❯ /resume"
                && (r.starts_with("❯ ") || r.starts_with("● ") || r.trim_start().starts_with("⎿ "))
        })
        .collect();
    assert_eq!(
        rows,
        [
            format!("❯ {TITLE}"),
            format!("● {ANSWER}"),
            format!("❯ {BODY}"),
            "● Saved answer 108".into(),
            "❯ /cost".into(),
            "  ⎿  Saved cost: $0.0108".into()
        ],
        "{preview}"
    );
    for hidden in [
        "IDE_SECRET_108",
        "across blocks",
        "</ide_selection>",
        "META_SECRET_108",
        "TOOL_SECRET_108",
        "RESULT_SIBLING_108",
        "aW1hZ2UxMDg=",
        "bWVkaWEtMTA4",
        "COMMAND_CAVEAT_108",
    ] {
        assert!(
            !preview.contains(hidden),
            "legacy preview exposed {hidden}:\n{preview}"
        );
    }
}

#[test]
fn native_resume_preview_preserves_literal_xml_roles_and_local_command_output() {
    const TITLE: &str = "native-xml-probe-106";
    const USER: &str = "Config <entry>ON_106</entry> then continue";
    const ANSWER: &str = "Literal <command-name>/SAMPLE_106</command-name> is user documentation.";
    const STDOUT: &str = "Total cost:            $0.0106";
    let (cwd, config) = trusted_tui_scratch("native-xml-preview");
    let id = "e1234567-0000-4000-8000-000000000106";
    let messages = serde_json::json!([
        {"role":"user", "content":USER}, {"role":"assistant", "content":ANSWER},
        {"role":"user", "content":"Next question 106"}, {"role":"assistant", "content":"Next answer 106"},
    ]);
    // record_local_command persists these three rows only on the rich track.
    // Seed saved stdout: recomputing /cost now would not yield this amount.
    let rich = serde_json::json!([
        {"role":"user", "content":[{"Text":USER}]},
        {"role":"assistant", "content":[{"Text":ANSWER}]},
        {"role":"user", "isMeta":true, "content":[{"Text":"<local-command-caveat>HIDDEN_CAVEAT_106</local-command-caveat>"}]},
        {"role":"user", "content":[{"Text":"<command-name>/cost</command-name>\n            <command-message>cost</command-message>\n            <command-args></command-args>"}]},
        {"role":"user", "content":[{"Text":format!("<local-command-stdout>{STDOUT}</local-command-stdout>")}]},
        {"role":"user", "content":[{"Text":"Next question 106"}]},
        {"role":"assistant", "content":[{"Text":"Next answer 106"}]},
    ]);
    let record = seed_native_session(&config, &cwd, id, TITLE, None, 10, 10, messages.clone());
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    saved["rich_history"] = rich.clone();
    let original = serde_json::to_vec(&saved).unwrap();
    std::fs::write(&record, &original).unwrap();

    let provider = ScriptedProvider::start(vec![]);
    let size = PtySize::new(110, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("FORCE_COLOR", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "new composer", |v| v.contains(PROMPT_FOOTER));
    session.write_input(b"/resume\r").unwrap();
    capture.wait(&mut session, "selected native XML session", |v| {
        v.lines().any(|r| r.trim() == format!("❯ {TITLE}"))
    });
    let session_files = || {
        std::fs::read_dir(record.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = session_files();
    session.write_input(b"\x16").unwrap();
    let preview = capture.wait(&mut session, "Ctrl+V preview", |v| {
        v.contains("Enter to resume")
    });
    assert_eq!(
        session_files(),
        before,
        "preview created or removed a session"
    );
    assert_eq!(
        std::fs::read(&record).unwrap(),
        original,
        "preview rewrote the source record"
    );
    session.write_input(b"\r").unwrap();
    capture.wait(&mut session, "resumed the previewed session", |v| {
        v.contains(&format!("Resumed session: {id}")) && composer_row(v, '❯', "")
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "reading view", |v| v.contains("to show all"));
    session.write_input(b"\x05").unwrap();
    let reader = capture.wait(&mut session, "expanded reading view", |v| {
        v.contains("to collapse")
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "returned composer", |v| {
        composer_row(v, '❯', "") && !v.contains("to collapse")
    });
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    assert_no_prompt_request(&provider, "after preview, resume and exit");
    let after: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    assert_eq!(after["messages"], messages);
    assert_eq!(after["rich_history"], rich);

    let expected = [
        format!("❯ {USER}"),
        format!("● {ANSWER}"),
        "❯ /cost".into(),
        format!("  ⎿  {STDOUT}"),
        "❯ Next question 106".into(),
        "● Next answer 106".into(),
    ];
    for (stage, view) in [("Ctrl+O expanded", &reader), ("Ctrl+V preview", &preview)] {
        for hidden in [
            "HIDDEN_CAVEAT_106",
            "<local-command-caveat>",
            "<local-command-stdout>",
            "<command-message>",
            "<command-args>",
        ] {
            assert!(!view.contains(hidden), "{stage} leaked {hidden}:\n{view}");
        }
        let rows: Vec<_> = view
            .lines()
            .filter(|&r| {
                r != "❯ /resume"
                    && (r.starts_with("❯ ")
                        || r.starts_with("● ")
                        || r.trim_start().starts_with("⎿ "))
            })
            .collect();
        assert_eq!(rows, expected, "{stage} body and roles:\n{view}");
    }
}

#[test]
fn resumed_user_text_blocks_follow_canonical_turns_without_exposing_attachments() {
    const HEAD: &str = "Shared prompt 98";
    const SECOND: &str = "  第一行\n    正文  qv第二段";
    const END: &str = " 末尾";
    const QUERY: &str = "qv第二段";
    const DRAFT: &str = "unsent resume check 98";
    const A1: &str = "Saved first answer";
    const A2: &str = "Saved second answer";
    const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=";
    let (cwd, config) = trusted_tui_scratch("resume-split-user-blocks");
    let id = "e1234567-0000-4000-8000-000000000098";
    let messages = serde_json::json!([
        {"role":"user", "content":format!("{HEAD}{SECOND}{END}")}, {"role":"assistant", "content":A1},
        {"role":"user", "content":HEAD}, {"role":"assistant", "content":A2},
    ]);
    let rich = serde_json::json!([
        {"role":"user", "content":[{"Text":HEAD}, {"Text":SECOND}, {"Text":END}]},
        {"role":"assistant", "content":[{"ToolUse":{"id":"read-98", "name":"Read", "input":{"file_path":"sample98.txt"}}}]},
        {"role":"user", "content":[{"ToolResult":{"id":"read-98", "content":"tool proof 98", "is_error":false}}]},
        {"role":"user", "isMeta":true, "content":[{"Text":"META_ONLY_98"}]},
        {"role":"assistant", "content":[{"Text":A1}]},
        {"role":"user", "content":[{"Text":HEAD}, {"Text":"PLAIN_ATTACHMENT_98"}, {"Image":IMAGE},
            {"InstructionAttachment":{"path":"rules98.txt", "content":"INSTRUCTION_ONLY_98"}}]},
        {"role":"assistant", "content":[{"Text":A2}]},
    ]);
    let record = seed_native_session(
        &config,
        &cwd,
        id,
        "canonical text blocks",
        None,
        10,
        10,
        messages.clone(),
    );
    let mut source: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    source["rich_history"] = rich.clone();
    std::fs::write(&record, serde_json::to_vec(&source).unwrap()).unwrap();

    let provider = ScriptedProvider::start(vec![]);
    let size = PtySize::new(100, 24).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("FORCE_COLOR", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(&mut session, "draft before opening transcript", |v| {
        composer_row(v, '❯', DRAFT)
    });
    session.write_input(b"\x0f").unwrap();
    let compact = capture.wait(&mut session, "both resumed turns", |v| {
        v.contains(A2) && v.contains("to show all")
    });
    session.write_input(b"\x05").unwrap();
    let expanded = capture.wait(&mut session, "expanded rich transcript", |v| {
        v.contains(A2) && v.contains("to collapse")
    });
    assert!(
        expanded.lines().any(|r| r == "Tool: Read(sample98.txt)")
            && expanded.lines().any(|r| r == "  ⎿  tool proof 98"),
        "rich track was not restored:\n{expanded}"
    );

    session.write_input(b"/").unwrap();
    capture.wait(&mut session, "current session find", |v| {
        v.lines().last().is_some_and(|r| r.trim() == "Find:")
    });
    session.write_input(QUERY.as_bytes()).unwrap();
    capture.wait(&mut session, "query literal", |v| {
        v.lines()
            .last()
            .is_some_and(|r| r.trim() == format!("Find: {QUERY}"))
    });
    session.write_input(b"\r").unwrap();
    let search = capture.wait(&mut session, "search completed", |v| {
        v.lines()
            .last()
            .is_some_and(|r| r.contains("1/1") || r.contains("No matches"))
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "same unsent draft", |v| {
        composer_row(v, '❯', DRAFT)
    });
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "draft still editable", |v| {
        composer_row(v, '❯', "unsent resume check 98!")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "clear draft", |v| composer_row(v, '❯', ""));
    let (out, code) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&out));
    assert_no_prompt_request(&provider, "after reading saved prompts");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    assert_eq!(saved["messages"], messages);
    assert_eq!(saved["rich_history"], rich);

    for (view, show_result) in [(&compact, false), (&expanded, true)] {
        let mut rows = view
            .lines()
            .skip_while(|r| !transcript_range(r).is_some_and(|r| r.0 == 1));
        rows.next().expect("all saved turns fit on one page");
        let mut body: Vec<_> = rows.take_while(|r| !r.contains("ctrl+o")).collect();
        while body.last() == Some(&"") {
            body.pop();
        }
        let mut expected = vec![
            "❯ Shared prompt 98  第一行",
            "      正文  qv第二段 末尾",
            "Tool: Read(sample98.txt)",
        ];
        if show_result {
            expected.push("  ⎿  tool proof 98");
            // Expanded results stay attached to their call, then the next
            // assistant reply starts its own block. Compact mode hides this
            // successful result, so ToolUse -> Assistant has no extra gap.
            expected.push("");
        }
        expected.extend([
            "● Saved first answer",
            "",
            "❯ Shared prompt 98",
            "",
            "● Saved second answer",
        ]);
        assert_eq!(
            body,
            expected,
            "reconstructed prompts or role markers differ:\n{view}\nfind footer: {:?}",
            search.lines().last()
        );
    }
    assert!(
        search.lines().last().is_some_and(|r| r.contains("1/1"))
            && search.lines().any(|r| r == "      正文  qv第二段 末尾"),
        "only the second text block of the first user turn should match:\n{search}"
    );
}

#[test]
fn monochrome_reading_view_distinguishes_tool_calls_at_the_48_column_boundary() {
    const QUESTION: &str = "Inspect the sample";
    const CALL: &str = "Read(sample.txt)";
    const RESULT: &str = "sample result";
    let (cwd, config) = trusted_tui_scratch("monochrome-conversation-roles");
    let id = "e1234567-0000-4000-8000-000000000048";
    let record = seed_native_session(
        &config,
        &cwd,
        id,
        "role markers",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": QUESTION},
            {"role": "assistant", "content": CALL},
        ]),
    );
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    saved["rich_history"] = serde_json::json!([
        {"role": "user", "content": [{"Text": QUESTION}]},
        {"role": "assistant", "content": [{"ToolUse": {"id": "read-48", "name": "Read", "input": {"file_path": "sample.txt"}}}]},
        {"role": "user", "content": [{"ToolResult": {"id": "read-48", "content": RESULT, "is_error": false}}]},
        {"role": "assistant", "content": [{"Text": CALL}]},
    ]);
    std::fs::write(record, serde_json::to_vec(&saved).unwrap()).unwrap();

    let size = PtySize::new(48, 22).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", "http://127.0.0.1:9"],
        &[
            ("FORCE_COLOR", "0"),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "48-column reading view", |v| {
        v.contains("ctrl+e show all")
    });
    let expanded = |v: &str| {
        v.contains("ctrl+e collapse") && v.contains(RESULT) && v.matches(CALL).count() >= 2
    };
    session.write_input(b"\x05").unwrap();
    let wide = capture.wait(&mut session, "48-column expanded reading view", expanded);
    capture.resize(&mut session, PtySize::new(47, 20).unwrap());
    session.write_input(b"\x05").unwrap();
    capture.wait(&mut session, "collapsed after resize", |v| {
        v.contains("ctrl+e show all") && !v.contains(RESULT)
    });
    session.write_input(b"\x05").unwrap();
    let narrow = capture.wait(&mut session, "47-column expanded reading view", expanded);
    session.write_input(b"\x0f").unwrap();
    session.write_input(b"draft after resize").unwrap();
    capture.wait(
        &mut session,
        "editable composer after closing the reading view",
        |v| composer_row(v, '❯', "draft after resize") && !v.contains("ctrl+e collapse"),
    );
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "draft cleared", |v| composer_row(v, '❯', ""));
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));

    for (view, prefix) in [(&wide, "Tool: "), (&narrow, "◇ ")] {
        // Ignore retained scrollback above the current transcript header.
        let rows: Vec<_> = view.lines().collect();
        let footer = rows.iter().rposition(|r| r.contains("ctrl+e")).unwrap();
        let header = rows[..footer]
            .iter()
            .rposition(|r| transcript_range(r).is_some())
            .unwrap();
        let roles: Vec<_> = rows[header + 1..footer]
            .iter()
            .copied()
            .filter(|r| r.contains(QUESTION) || r.contains(CALL))
            .collect();
        assert_eq!(
            roles,
            [
                format!("❯ {QUESTION}"),
                format!("{prefix}{CALL}"),
                format!("● {CALL}")
            ],
            "monochrome roles at 48 and 47 columns respectively:\n{wide}\n--- resized ---\n{narrow}"
        );
    }
}

#[test]
fn markdown_table_wraps_joined_emoji_like_equal_width_ascii_after_resize() {
    let (cwd, config) = trusted_tui_scratch("table-grapheme-wrap");
    let id = "e1234567-0000-4000-8000-000000000028";
    // Both cells use 34 columns: 2 + 16 + 2 + 14. At 28 columns the
    // assistant gutter, grid and safety margin leave 18 for the cell.
    let answer = concat!(
        "| Payload |\n| --- |\n",
        "| AB1234567890123456CDabcdefgh_END-A |\n",
        "| 👩‍💻1234567890123456👩‍💻abcdefgh_END-B |"
    );
    seed_native_session(
        &config,
        &cwd,
        id,
        "table wrap",
        None,
        10,
        10,
        serde_json::json!([
            {"role": "user", "content": "Show the table"},
            {"role": "assistant", "content": answer},
        ]),
    );
    let size = PtySize::new(80, 22).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", "http://127.0.0.1:9"],
        &[("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0")],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    let wide = capture.wait(&mut session, "wide table", |v| {
        v.contains("to show all") && v.contains("END-B")
    });
    capture.resize(&mut session, PtySize::new(28, 22).unwrap());
    let narrow = capture.wait(&mut session, "narrow table", |v| {
        v.lines().any(|r| r.starts_with("ctrl+o back")) && v.contains("Payload")
    });

    // This ASCII range is the application's own logical row count, not
    // a count of cells or visual wraps in the ConPTY replay of the emoji.
    let total = |view: &str| -> usize {
        view.lines()
            .find_map(|r| transcript_range(r).filter(|r| r.0 == 1).map(|r| r.2))
            .unwrap_or_else(|| panic!("no complete transcript range:\n{view}"))
    };
    for view in [&wide, &narrow] {
        assert!(
            view.contains("┌") && view.contains("└") && view.contains("END-A"),
            "{view}"
        );
    }
    assert_eq!(
        total(&narrow),
        total(&wide) + 2,
        "each equal-width table cell should gain just one continuation row:\n{wide}\n--- 28 columns ---\n{narrow}"
    );
    assert!(
        narrow.contains("abcdefgh_END-B"),
        "emoji row lost its intact ASCII tail:\n{narrow}"
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "back to prompt", |v| {
        v.contains(PROMPT_FOOTER)
    });
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn assistant_markdown_matches_in_live_output_committed_history_and_ctrl_o() {
    const FIRST: &str = "**TuiBold** `gap   check`";
    const LAST: &str = "\n\n```text\n    codepoint  =  7\n```";
    const TITLE: &str = "● TuiBold gap   check";
    const DRAFT: &str = "editor proof";
    let assert_answer = |view: &str, stage: &str, code_visible: bool, metadata: bool| {
        assert_eq!(view.matches("TuiBold").count(), 1, "{stage}:\n{view}");
        let mut rows = view.lines();
        let title = rows.find(|row| row.contains("TuiBold")).unwrap();
        let title = if stage == "live band" {
            assert!(title.ends_with('▌'), "missing live cursor:\n{view}");
            assert_eq!(
                view.matches('▌').count(),
                1,
                "duplicate live cursor:\n{view}"
            );
            title.strip_suffix('▌').unwrap()
        } else {
            assert!(
                !view.contains('▌'),
                "cursor committed into {stage}:\n{view}"
            );
            title
        };
        assert!(
            title == TITLE
                || (metadata
                    && title
                        .strip_prefix(TITLE)
                        .is_some_and(|s| s.starts_with(' '))),
            "{stage} lost the role marker, Markdown rendering, or literal spacing:\n{view}"
        );
        assert!(
            !title.contains(['*', '`']) && !view.contains("```"),
            "{stage}:\n{view}"
        );
        assert_eq!(
            view.matches("codepoint").count(),
            usize::from(code_visible),
            "{stage}:\n{view}"
        );
        if code_visible {
            assert_eq!(
                rows.find(|row| row.contains("codepoint")),
                Some("      codepoint  =  7"),
                "{stage}: two gutter cells, four code spaces and literal inner spaces:\n{view}"
            );
        }
    };

    let (cwd, config) = trusted_tui_scratch("assistant-markdown-three-views");
    let id = "e1234567-0000-4000-8000-000000000004";
    let record = config
        .join("data")
        .join("sessions")
        .join(format!("{id}.json"));
    let provider = DelayedSseProvider::with_chunks(FIRST, LAST);
    let mut session = spawn_tui(
        &cwd,
        &config,
        &["--base-url", &provider.address, "--session-id", id],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
    );
    let mut capture = ResizeCapture::new(PtySize::default_size());
    capture.wait(&mut session, "initial composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"show the format\r").unwrap();
    let live = capture.wait(&mut session, "first SSE batch before release", |v| {
        v.lines()
            .any(|row| row.contains("TuiBold") && row.contains("check"))
    });
    assert_answer(&live, "live band", false, false);
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(&mut session, "busy editor before final batch", |view| {
        composer_row(view, '❯', DRAFT)
    });

    provider.release_final();
    capture.wait(&mut session, "draft returned to idle composer", |view| {
        composer_row(view, '❯', DRAFT)
            && view.contains("codepoint")
            && view.contains("F1 for shortcuts")
    });
    session.write_input(b"!").unwrap();
    let edited = format!("{DRAFT}!");
    let committed = capture.wait(
        &mut session,
        "edited idle composer after completion",
        |view| composer_row(view, '❯', &edited) && view.contains("F1 for shortcuts"),
    );
    assert_answer(&committed, "permanent terminal history", true, false);
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "idle editor cleared", |v| {
        composer_row(v, '❯', "") && !v.contains(DRAFT)
    });

    session.write_input(b"\x0f").unwrap();
    let detail = capture.wait(&mut session, "Ctrl+O reading view", |v| {
        v.contains("Showing detailed transcript")
    });
    let rows: Vec<_> = detail.lines().collect();
    let footer = rows
        .iter()
        .rposition(|r| r.contains("Showing detailed transcript"))
        .unwrap();
    let header = rows[..footer]
        .iter()
        .rposition(|r| transcript_range(r).is_some())
        .expect("the transcript row range precedes its footer");
    assert_answer(
        &rows[header + 1..footer].join("\n"),
        "Ctrl+O transcript body",
        true,
        true,
    );
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "return from transcript", |v| {
        v.contains(PROMPT_FOOTER) && !v.contains("Showing detailed transcript")
    });
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    provider.assert_server_ok();

    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let assistants: Vec<_> = saved["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .map(|m| m["content"].as_str().expect("stored assistant text"))
        .collect();
    assert_eq!(assistants, [format!("{FIRST}{LAST}").as_str()]);
}

#[test]
fn status_uses_the_started_model_and_build_version() {
    let (cwd, config) = trusted_tui_scratch("status-model-version");
    let (bytes, code) = run_to_exit(
        &[&binary().to_string_lossy(), "--version"],
        &cwd,
        isolated_env(&config, &cwd).as_deref(),
        Duration::from_secs(30),
    );
    assert_eq!(code, 0, "{}", sample(&bytes));
    let version_line = screen_view(&bytes);
    let cli_version = version_line
        .split_whitespace()
        .next()
        .expect("CLI compatibility version");
    let path = config.join("config.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings["current_provider_id"] = "fixture".into();
    settings["customApiKeyStored"] = "rootValueCanary".into();
    settings["providers"] = serde_json::json!([{
        "id": "fixture", "name": "Fixture profile", "model": "fixture-model", "api_format": "anthropic",
        "base_url": "http://fixtureUser:pwdCanary@127.0.0.1:9/pathCanary?key=queryCanary",
        "api_key_env": "CODENESS_TEST_CONFIG_REFERENCE"
    }]);
    std::fs::write(path, serde_json::to_vec(&settings).unwrap()).unwrap();
    let mut session = spawn_tui(
        &cwd,
        &config,
        &["--base-url", "http://127.0.0.1:9"],
        &[("CODENESS_TEST_CONFIG_REFERENCE", "shortKeyCanary")],
    );
    let mut capture = ResizeCapture::new(PtySize::default_size());
    let welcome = capture.wait(&mut session, "initial composer", |view| {
        view.contains(PROMPT_FOOTER) && view.contains("CodeNess v")
    });
    let build_version = welcome
        .split_once("CodeNess v")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .expect("welcome build version");
    assert_eq!(build_version, env!("CARGO_PKG_VERSION"));
    session.write_input(b"/status\r").unwrap();
    let status = capture.wait(&mut session, "Status tab model and version", |view| {
        let mut body = view.lines();
        if !body.any(|row| {
            ["Status", "Config", "Usage"]
                .iter()
                .all(|t| row.contains(*t))
        }) {
            return false;
        }
        let field = |label: &str, value: &str| {
            body.clone().any(|row| {
                row.trim_start().strip_prefix(label).is_some_and(|field| {
                    field.trim_start_matches(':').split_whitespace().next() == Some(value)
                })
            })
        };
        field("Model", "claude-opus-5")
            && field("Rust build", build_version)
            && field("CLI compatibility", cli_version)
            && view.contains("Authentication: API key configured")
            && view.contains("API protocol: anthropic")
            && view.contains("0 connected")
    });
    assert!(!status.contains("Fixture profile"));
    session.write_input(b"\t").unwrap();
    let config_view = capture.wait(&mut session, "configured credential and endpoint", |view| {
        view.contains("Environment reference configured") && view.contains("http://127.0.0.1:9")
    });
    for needle in [
        "shortKeyCanary",
        "rootValueCanary",
        "pwdCanary",
        "pathCanary",
        "queryCanary",
    ] {
        assert!(
            !config_view.contains(needle),
            "configuration field exposed {needle}"
        );
        assert!(
            !String::from_utf8_lossy(&capture.bytes).contains(needle),
            "terminal stream exposed {needle}"
        );
    }
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "close Status tab", |view| {
        view.contains("Status dialog dismissed")
    });
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn resizing_the_prompt_keeps_the_committed_answer_and_the_editable_draft() {
    const ANSWER: &str = "上轮回答要保留";
    const DRAFT: &str = "草稿";
    let (cwd, config) = trusted_tui_scratch("resize-conversation");
    let provider = ScriptedProvider::start(vec![assistant_text(ANSWER)]);
    let initial = PtySize::new(42, 22).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address],
        &[("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0")],
        initial,
    );
    let mut capture = ResizeCapture::new(initial);
    capture.wait(&mut session, "initial prompt", |view| {
        view.contains(PROMPT_FOOTER)
    });
    session.write_input(b"first turn\r").unwrap();
    capture.wait(&mut session, "completed turn", |view| {
        view.contains(ANSWER) && view.contains(PROMPT_FOOTER)
    });
    session.write_input(DRAFT.as_bytes()).unwrap();
    capture.wait(&mut session, "editable draft", |view| {
        view.contains(ANSWER) && composer_row(view, '❯', DRAFT)
    });
    let mut draft = DRAFT.to_owned();
    for (cols, rows, next) in [(68, 22, "宽"), (31, 22, "窄"), (42, 14, "矮")] {
        capture.resize(&mut session, PtySize::new(cols, rows).unwrap());
        session.write_input(next.as_bytes()).unwrap();
        draft.push_str(next);
        let view = capture.wait(&mut session, "editable draft after resize", |view| {
            composer_row(view, '❯', &draft)
        });
        assert_eq!(view.matches(ANSWER).count(), 1, "{view}");
        assert_eq!(view.matches(draft.as_str()).count(), 1, "{view}");
    }
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "cleared composer", |view| {
        view.contains(PROMPT_FOOTER) && composer_row(view, '❯', "") && !view.contains(DRAFT)
    });
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn resizing_during_delayed_sse_preserves_the_question_answer_and_editable_draft() {
    const QUESTION: &str = "本轮短问题";
    const FIRST: &str = "首批流式正文";
    const FINAL: &str = "首批流式正文；最终补全";
    const DRAFT: &str = "下一轮草稿";
    const PROBE: &str = "琥";
    let (cwd, config) = trusted_tui_scratch("resize-during-delayed-sse");
    let provider = DelayedSseProvider::start();
    let initial = PtySize::new(92, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address],
        &[
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CODENESS_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        initial,
    );
    let mut capture = ResizeCapture::new(initial);
    capture.wait(&mut session, "initial prompt", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(QUESTION.as_bytes()).unwrap();
    capture.wait(&mut session, "question typed", |v| {
        composer_row(v, '❯', QUESTION)
    });
    session.write_input(b"\r").unwrap();
    capture.wait(&mut session, "first SSE batch", |v| v.contains(FIRST));
    let request = provider
        .requests
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
    assert!(request["messages"].to_string().contains(QUESTION));

    session.write_input(DRAFT.as_bytes()).unwrap();
    let before = capture.wait(&mut session, "busy draft", |v| composer_row(v, '❯', DRAFT));
    let visible_once = |v: &str, draft: &str| {
        for text in [QUESTION, FIRST, draft] {
            assert_eq!(v.matches(text).count(), 1, "expected one {text:?}:\n{v}");
        }
        assert!(!v.contains("最终补全"), "premature final batch:\n{v}");
    };
    visible_once(&before, DRAFT);
    assert!(!before.contains(PROBE));

    capture.resize(&mut session, PtySize::new(64, 24).unwrap());
    session.write_input(PROBE.as_bytes()).unwrap();
    let marked = format!("{DRAFT}{PROBE}");
    let after = capture.wait(&mut session, "busy draft after resize", |v| {
        composer_row(v, '❯', &marked)
    });
    visible_once(&after, &marked);
    assert_eq!(
        after.matches(DRAFT).count(),
        1,
        "stale unmarked draft:\n{after}"
    );
    session.write_input(b"\x7f").unwrap();
    let restored = capture.wait(&mut session, "remove resize probe", |v| {
        composer_row(v, '❯', DRAFT) && !v.contains(PROBE)
    });
    visible_once(&restored, DRAFT);

    provider.release_final();
    let idle = capture.wait(&mut session, "completed answer and idle composer", |v| {
        v.contains(FINAL) && composer_row(v, '❯', DRAFT)
    });
    assert_eq!(idle.matches(FINAL).count(), 1, "{idle}");
    assert_eq!(idle.matches(DRAFT).count(), 1, "{idle}");
    session.write_input(b"!").unwrap();
    let edited = format!("{DRAFT}!");
    capture.wait(&mut session, "edit original draft after completion", |v| {
        composer_row(v, '❯', &edited) && v.contains(FINAL)
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "cleared composer", |v| {
        composer_row(v, '❯', "") && !v.contains(DRAFT)
    });
    provider.assert_server_ok();
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn a_draft_typed_during_streaming_stays_visible_and_returns_to_the_composer() {
    const QUESTION: &str = "检查中文输入";
    const DRAFT: &str = "先保留这份草稿";
    let (cwd, config) = trusted_tui_scratch("live-follow-up");
    let provider = DelayedSseProvider::start();
    let mut session = spawn_tui(
        &cwd,
        &config,
        &["--base-url", &provider.address],
        &[
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CODENESS_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
    );
    let mut bytes = Vec::new();
    let wait = |session: &mut PtySession, bytes: &mut Vec<u8>, expected: &[&str]| {
        assert!(
            pump_until(session, bytes, Duration::from_secs(15), |raw| {
                let screen = screen_view(raw);
                expected.iter().all(|text| screen.contains(text))
            }),
            "expected {expected:?} on screen:\n{}",
            screen_view(&*bytes)
        );
    };
    wait(&mut session, &mut bytes, &[PROMPT_FOOTER, "claude-opus-5"]);
    session.write_input(QUESTION.as_bytes()).unwrap();
    wait(&mut session, &mut bytes, &[QUESTION]);
    session.write_input(b"\r").unwrap();
    wait(&mut session, &mut bytes, &["首批流式正文"]);
    let request = provider
        .requests
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
    assert_eq!(request["model"], "claude-opus-5");
    assert!(request["messages"].to_string().contains(QUESTION));

    session.write_input(DRAFT.as_bytes()).unwrap();
    wait(&mut session, &mut bytes, &["首批流式正文", DRAFT]);
    assert_eq!(screen_view(&bytes).matches(DRAFT).count(), 1);
    provider.release_final();
    assert!(
        pump_until(&mut session, &mut bytes, Duration::from_secs(20), |raw| {
            let screen = screen_view(raw);
            screen.contains("最终补全")
                && screen
                    .lines()
                    .any(|row| row.trim_start().starts_with('❯') && row.contains(DRAFT))
        }),
        "the completed turn must return the draft to the idle composer:\n{}",
        screen_view(&bytes)
    );
    session.write_input(b"\x15").unwrap();
    wait(&mut session, &mut bytes, &[PROMPT_FOOTER]);
    let (output, code) = quit_with_exit_command(&mut session, bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

#[test]
fn reference_windows_chat_shows_the_created_file_preview_and_full_transcript() {
    let (cwd, config) = trusted_tui_scratch("reference-write-preview");
    let content = (1..=12)
        .map(|i| format!("<div>line-{i:02}</div>\n"))
        .collect::<String>();
    let provider = ScriptedProvider::start(vec![
        tool_use(
            "write-ref",
            "Write",
            serde_json::json!({"file_path":"preview.html","content":content}),
        ),
        assistant_text("文件已创建。"),
    ]);
    let mut session = spawn_tui(
        &cwd,
        &config,
        &[
            "--base-url",
            &provider.address,
            "--allowed-tools",
            "Write",
            "--permission-mode",
            "acceptEdits",
        ],
        &[
            ("FORCE_COLOR", "3"),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
    );
    let mut cap = ResizeCapture::new(session.size());
    let idle_composer = |v: &str| {
        composer_row(v, '❯', "") && v.contains("accept edits on") && !v.contains("to interrupt")
    };
    cap.wait(&mut session, "ready for file preview", idle_composer);
    session.write_input("生成页面\r".as_bytes()).unwrap();
    let idle = cap.wait(&mut session, "file result and answer committed", |v| {
        v.contains("文件已创建。") && idle_composer(v)
    });
    let rows: Vec<_> = idle.lines().collect();
    let at = |s: &str| {
        rows.iter()
            .position(|r| r.contains(s))
            .unwrap_or_else(|| panic!("missing {s}:\n{idle}"))
    };
    assert_eq!(
        at("Tool: Write(preview.html)"),
        at("❯ 生成页面") + 2,
        "{idle}"
    );
    assert_eq!(
        at("⎿  Wrote 12 lines to preview.html"),
        at("Tool: Write(preview.html)") + 1
    );
    assert!(at("10 <div>line-10</div>") < at("… +2 lines (ctrl+o to expand)"));
    assert!(!idle.contains("line-11") && !idle.contains("line-12"));
    assert!(at("● 文件已创建。") > at("… +2 lines (ctrl+o to expand)") + 1);
    assert_eq!(
        std::fs::read_to_string(cwd.join("preview.html")).unwrap(),
        content
    );
    let _first = provider.next_request(&mut session, &mut cap.bytes, "first tool request");
    let result = provider.next_request(&mut session, &mut cap.bytes, "returning the write receipt");
    let body = String::from_utf8(result).unwrap();
    assert!(body.contains("File created successfully at:"));
    assert!(!body.contains("ctrl+o to expand"));
    session.write_input(b"\x0f").unwrap();
    cap.wait(&mut session, "expanded file has line twelve", |v| {
        v.contains("12 <div>line-12</div>") && v.contains("Showing detailed transcript")
    });
    session.write_input(b"\x0f").unwrap();
    cap.wait(&mut session, "back to the composer", idle_composer);
    let (_, code) = quit_with_exit_command(&mut session, cap.bytes);
    assert_eq!(code, 0);
}

#[test]
fn hiding_the_footer_hint_keeps_shortcuts_and_drafts_working_after_restart() {
    let (cwd, config) = trusted_tui_scratch("shortcut-hint-preference");
    let start = || spawn_tui(&cwd, &config, &["--base-url", "http://127.0.0.1:9"], &[]);
    let mut session = start();
    let mut capture = ResizeCapture::new(session.size());
    capture.wait(&mut session, "hint enabled by default", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"/config\r").unwrap();
    capture.wait(&mut session, "config search box", |v| {
        v.contains("Search settings")
    });
    session.write_input(b"show shortcut hint").unwrap();
    capture.wait(&mut session, "filter to hint setting", |v| {
        v.contains("Show shortcut hint") && !v.contains("Auto-compact")
    });
    session.write_input(b"\r \r").unwrap();
    capture.wait(&mut session, "config saved", |v| {
        !v.contains("Space to change") && composer_row(v, '❯', "")
    });
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config.join("config.json")).unwrap()).unwrap();
    assert_eq!(settings["showShortcutHint"], false);
    let (_, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0);
    let mut session = start();
    let mut capture = ResizeCapture::new(session.size());
    capture.wait(&mut session, "clean footer after restart", |v| {
        composer_row(v, '❯', "")
            && v.lines().any(compact_fixture_usage_footer)
            && !v.contains("for shortcuts")
    });
    session.write_input(b"Hi?").unwrap();
    capture.wait(&mut session, "literal punctuation", |v| {
        composer_row(v, '❯', "Hi?") && !v.contains("for shortcuts")
    });
    session.write_input(b"\x1bOP").unwrap();
    capture.wait(&mut session, "help still works", |v| {
        v.contains("F1 to close") && composer_row(v, '❯', "Hi?")
    });
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "draft restored", |v| {
        composer_row(v, '❯', "Hi?") && !v.contains("F1 to close")
    });
    session.write_input(b"\x15").unwrap();
    capture.wait(&mut session, "editable prompt", |v| {
        composer_row(v, '❯', "") && !v.contains("Hi?")
    });
    let (_, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0);
}

#[test]
fn queued_followup_keeps_the_composer_live_across_both_replies() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let first = DelayedSseProvider::on_listener(listener.try_clone().unwrap(), "第一段", "已完成");
    let (mut session, mut capture, _) = multiline_fixture("continuous-composer", &first.address);
    session.write_input(b"?").unwrap();
    capture.wait(&mut session, "shortcut key opens menu", |v| {
        v.contains("Shortcuts") && v.contains("to close")
    });
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "back to empty composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input("问题一".as_bytes()).unwrap();
    capture.wait(&mut session, "help stays discoverable while typing", |v| {
        v.contains("F1 for shortcuts")
    });
    session.write_input(b"\x1bOP").unwrap();
    capture.wait(&mut session, "F1 opens help without eating draft", |v| {
        v.contains("Shortcuts") && composer_row(v, '❯', "问题一")
    });
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "draft editor restored", |v| {
        v.contains("F1 for shortcuts") && composer_row(v, '❯', "问题一")
    });
    session.write_input("\r问题二".as_bytes()).unwrap();
    capture.wait(&mut session, "type immediately after sending", |v| {
        v.contains("第一段") && composer_row(v, '❯', "问题二")
    });
    let second = DelayedSseProvider::on_listener(listener, "第二段", "已完成");
    session.write_input(b"\r").unwrap();
    capture.wait(
        &mut session,
        "follow-up queued and editor still visible",
        |v| v.contains("queued for next turn") && composer_row(v, '❯', ""),
    );
    first.release_final();
    capture.wait(&mut session, "queued provider turn started", |v| {
        v.contains("第二段")
    });
    session.write_input("A中C\x1b[DB".as_bytes()).unwrap();
    let live = capture.wait(&mut session, "edit inside a queued turn", |v| {
        composer_row(v, '❯', "A中BC") && v.contains("第二段")
    });
    assert!(
        live.contains("第一段已完成") && live.contains("问题二"),
        "{live}"
    );
    let size = session.size();
    assert!(
        pump_until(
            &mut session,
            &mut capture.bytes,
            Duration::from_secs(5),
            |bytes| {
                let (screen, (x, y)) = terminal_view::screen_and_cursor_at(bytes, size);
                x == 6
                    && screen
                        .lines()
                        .nth(y)
                        .is_some_and(|line| composer_row(line, '❯', "A中BC"))
            }
        ),
        "the cursor must stay between B and C on the editable row"
    );
    second.release_final();
    let idle = capture.wait(&mut session, "draft returned without another Enter", |v| {
        v.contains("第二段已完成") && composer_row(v, '❯', "A中BC")
    });
    let rows: Vec<_> = idle.lines().collect();
    let row = |text: &str| rows.iter().position(|line| line.contains(text)).unwrap();
    assert_eq!(row("问题二"), row("第一段已完成") + 2, "{idle}");
    assert!(rows[row("问题二") - 1].trim().is_empty(), "{idle}");
    assert!(!idle.contains("Run /login"), "{idle}");
    let body = second
        .requests
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    assert_wire_user_turns(&body, &["问题一", "问题二"]);
    session.write_input("文".as_bytes()).unwrap();
    capture.wait(&mut session, "caret preserved into idle", |v| {
        composer_row(v, '❯', "A中B文C")
    });
    session.write_input(b"\x15\x05\x15").unwrap();
    capture.wait(&mut session, "draft cleared", |v| composer_row(v, '❯', ""));
    first.assert_server_ok();
    second.assert_server_ok();
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
}

const MULTILINE_HINT: &str = "Multiline · Enter inserts a line · Esc to finish";
const F6: &[u8] = b"\x1b[17~";

fn multiline_fixture(tag: &str, address: &str) -> (PtySession, ResizeCapture, PathBuf) {
    let (cwd, config) = trusted_tui_scratch(tag);
    let id = "bd321aad-1dd2-4588-82b1-94fa5471c018";
    let size = PtySize::new(74, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", address, "--session-id", id, "--tools", ""],
        &[
            ("CODENESS_BASE_URL", address),
            ("ANTHROPIC_BASE_URL", address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "normal prompt before F6", |v| {
        v.contains(PROMPT_FOOTER) && composer_row(v, '❯', "") && !v.contains(MULTILINE_HINT)
    });
    let record = config
        .join("data")
        .join("sessions")
        .join(format!("{id}.json"));
    (session, capture, record)
}

fn draft_lines(view: &str, marker: char, expected: &[&str]) -> bool {
    view.lines()
        .collect::<Vec<_>>()
        .windows(expected.len())
        .any(|rows| {
            composer_row(rows[0], marker, expected[0])
                && rows[1..]
                    .iter()
                    .map(|row| row.trim_start())
                    .eq(expected[1..].iter().copied())
        })
}

fn composer_footer_visible(view: &str) -> bool {
    view.contains(PROMPT_FOOTER) || view.contains("F1 for shortcuts")
}

fn assert_no_prompt_request(provider: &ScriptedProvider, phase: &str) {
    match provider.requests.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {}
        Ok(body) => panic!(
            "unexpected POST {phase}: {}",
            String::from_utf8_lossy(&body)
        ),
        Err(error) => panic!("provider stopped {phase}: {error}"),
    }
}

fn assert_wire_user_turns(body: &[u8], expected: &[&str]) {
    let request: serde_json::Value = serde_json::from_slice(body).expect("Messages request JSON");
    let users: Vec<_> = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .collect();
    assert_eq!(
        users.len(),
        expected.len(),
        "unexpected user turns: {users:?}"
    );
    for (user, &prompt) in users.iter().zip(expected) {
        let content = &user["content"];
        if let Some(text) = content.as_str() {
            assert_eq!(text, prompt);
        } else {
            let parts: Vec<_> = content
                .as_array()
                .expect("user content blocks")
                .iter()
                .map(|part| part["text"].as_str().expect("text-only request"))
                .filter(|text| !text.starts_with("<system-reminder>"))
                .collect();
            assert_eq!(parts, [prompt], "expected one unsplit user text block");
        }
    }
}

fn wait_for_multiline_reply(session: &mut PtySession, capture: &mut ResizeCapture, reply: &str) {
    let size = session.size();
    assert!(
        pump_until(
            session,
            &mut capture.bytes,
            Duration::from_secs(20),
            |bytes| {
                let view = screen_view_at(bytes, size);
                view.contains(reply) && view.contains(PROMPT_FOOTER) && composer_row(&view, '❯', "")
            }
        ),
        "missing reply or idle composer:\n{}",
        screen_view_at(&capture.bytes, size)
    );
}

fn assert_saved_turns(record: &Path, expected: &[(&str, &str)]) {
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let turns: Vec<_> = saved["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect();
    assert_eq!(turns.as_slice(), expected, "{}", record.display());
}

/// Own an independent copy of every supported native clipboard format. The
/// snapshot and replacement share one OpenClipboard lease, so a concurrent
/// user copy cannot be overwritten between those operations. Restore only
/// while both the published sequence and clipboard owner belong to this fixture.
#[cfg(windows)]
mod clipboard_fixture {
    use std::ffi::c_void;
    use std::io;
    use std::sync::{Mutex, MutexGuard};

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleDuplicateData(handle: *mut c_void, format: u16, flags: u32) -> *mut c_void;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn CreateWindowExW(
            ex: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: *mut c_void,
            menu: *mut c_void,
            instance: *mut c_void,
            param: *mut c_void,
        ) -> *mut c_void;
        fn DestroyWindow(window: *mut c_void) -> i32;
        fn OpenClipboard(owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn EnumClipboardFormats(format: u32) -> u32;
        fn GetClipboardData(format: u32) -> *mut c_void;
        fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
        fn GetClipboardOwner() -> *mut c_void;
        fn GetClipboardSequenceNumber() -> u32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(memory: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(memory: *mut c_void) -> i32;
        fn GlobalFree(memory: *mut c_void) -> *mut c_void;
        fn GlobalSize(memory: *mut c_void) -> usize;
        fn SetLastError(error: u32);
        fn GetLastError() -> u32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn DeleteObject(object: *mut c_void) -> i32;
        fn DeleteMetaFile(object: *mut c_void) -> i32;
        fn DeleteEnhMetaFile(object: *mut c_void) -> i32;
    }

    struct Open(bool);
    impl Open {
        fn new(window: *mut c_void) -> io::Result<Self> {
            if unsafe { OpenClipboard(window) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Self(true))
            }
        }

        fn close(mut self) -> io::Result<()> {
            if unsafe { CloseClipboard() } == 0 {
                return Err(io::Error::last_os_error());
            }
            self.0 = false;
            Ok(())
        }
    }
    impl Drop for Open {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CloseClipboard();
                }
            }
        }
    }

    fn trace(stage: &str, window: *mut c_void) {
        if std::env::var_os("CODENESS_CLIPBOARD_SENTINEL_CHILD").is_some() {
            let owner = unsafe { GetClipboardOwner() };
            let owner = if owner == window {
                "fixture"
            } else if owner.is_null() {
                "none"
            } else {
                "external"
            };
            eprintln!(
                "CLIPBOARD_TRACE stage={stage} owner={owner} sequence={}",
                unsafe { GetClipboardSequenceNumber() }
            );
        }
    }

    fn window() -> io::Result<*mut c_void> {
        let class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                -3_isize as *mut c_void,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if window.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(window)
        }
    }

    struct SavedFormat {
        format: u32,
        handle: *mut c_void,
    }
    impl Drop for SavedFormat {
        fn drop(&mut self) {
            if self.handle.is_null() {
                return;
            }
            unsafe {
                match self.format {
                    2 | 9 | 0x82 => {
                        DeleteObject(self.handle);
                    }
                    14 | 0x8e => {
                        DeleteEnhMetaFile(self.handle);
                    }
                    3 | 0x83 => {
                        #[repr(C)]
                        struct MetafilePicture {
                            mode: i32,
                            x: i32,
                            y: i32,
                            metafile: *mut c_void,
                        }
                        let picture = GlobalLock(self.handle).cast::<MetafilePicture>();
                        if !picture.is_null() {
                            DeleteMetaFile((*picture).metafile);
                            GlobalUnlock(self.handle);
                        }
                        GlobalFree(self.handle);
                    }
                    _ => {
                        GlobalFree(self.handle);
                    }
                }
            }
        }
    }

    fn memory(bytes: &[u8]) -> io::Result<SavedFormat> {
        let handle = unsafe { GlobalAlloc(2, bytes.len().max(1)) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let saved = SavedFormat { format: 0, handle };
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(io::Error::last_os_error());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
            GlobalUnlock(handle);
        }
        Ok(saved)
    }

    pub(super) struct Clipboard {
        saved: Vec<SavedFormat>,
        window: *mut c_void,
        owned_sequence: Option<u32>,
        // Between EmptyClipboard and the first close/reopen, Windows has not
        // finished publishing its sequence number. This phase is entered only
        // while our OpenClipboard lock proves that we performed the mutation.
        publishing: bool,
        _serial: Option<MutexGuard<'static, ()>>,
    }
    impl Clipboard {
        pub(super) fn set(text: &str) -> io::Result<Self> {
            static SERIAL: Mutex<()> = Mutex::new(());
            let serial = SERIAL.lock().unwrap_or_else(|error| error.into_inner());
            let mut fixture = Self::replace(text)?;
            fixture._serial = Some(serial);
            Ok(fixture)
        }

        fn replace(text: &str) -> io::Result<Self> {
            Self::replace_after_close(text, || {})
        }

        fn replace_after_close(text: &str, after_close: impl FnOnce()) -> io::Result<Self> {
            let mut fixture = Self {
                saved: Vec::new(),
                window: std::ptr::null_mut(),
                owned_sequence: None,
                publishing: false,
                _serial: None,
            };
            fixture.window = window()?;
            let units = text
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>();
            let bytes = units
                .iter()
                .flat_map(|unit| unit.to_ne_bytes())
                .collect::<Vec<_>>();
            let mut replacement = memory(&bytes)?;
            let open = Open::new(fixture.window)?;
            trace("snapshot-open", fixture.window);
            let mut format = 0;
            loop {
                unsafe {
                    SetLastError(0);
                }
                format = unsafe { EnumClipboardFormats(format) };
                if format == 0 {
                    let error = unsafe { GetLastError() };
                    if error != 0 {
                        return Err(io::Error::from_raw_os_error(error as i32));
                    }
                    break;
                }
                // Owner-display and custom GDI object ranges need a live source
                // owner. Refuse before changing anything instead of losing them.
                if format == 0x80 || (0x300..=0x3ff).contains(&format) {
                    return Err(io::Error::other(
                        "clipboard has a format that cannot be independently preserved",
                    ));
                }
                let source = unsafe { GetClipboardData(format) };
                if source.is_null() {
                    return Err(io::Error::other("clipboard snapshot data unavailable"));
                }
                let copied = unsafe {
                    OleDuplicateData(source, u16::try_from(format).map_err(io::Error::other)?, 0)
                };
                if copied.is_null() {
                    return Err(io::Error::other(
                        "clipboard format cannot be independently copied",
                    ));
                }
                fixture.saved.push(SavedFormat {
                    format,
                    handle: copied,
                });
            }
            // OpenClipboard is still held across this transition. The old
            // format handles are independent; none refers back to the source.
            if unsafe { EmptyClipboard() } == 0 {
                return Err(io::Error::last_os_error());
            }
            fixture.publishing = true;
            trace("own-empty", fixture.window);
            if unsafe { SetClipboardData(13, replacement.handle) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            replacement.handle = std::ptr::null_mut(); // ownership transferred
            trace("own-set-before-close", fixture.window);
            open.close()?;
            trace("own-set-closed", fixture.window);
            after_close();
            fixture.observe_publication()?;
            Ok(fixture)
        }

        fn observe_publication(&mut self) -> io::Result<()> {
            assert!(self.publishing);
            let _open = Open::new(self.window)?;
            trace("publication-reopened", self.window);
            // Never adopt a latest sequence solely because it followed our
            // CloseClipboard. A user copy can win in that unlocked interval.
            if unsafe { GetClipboardOwner() } != self.window {
                self.publishing = false;
                self.owned_sequence = None;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "clipboard replaced by another owner during publication",
                ));
            }
            self.owned_sequence = Some(unsafe { GetClipboardSequenceNumber() });
            self.publishing = false;
            Ok(())
        }

        pub(super) fn still_owned(&self) -> bool {
            self.owned_sequence == Some(unsafe { GetClipboardSequenceNumber() })
                && unsafe { GetClipboardOwner() } == self.window
        }

        pub(super) fn restore(&mut self) -> io::Result<Option<u32>> {
            if self.publishing {
                match self.observe_publication() {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
                    result => result?,
                }
            }
            if self.owned_sequence.is_none() {
                return Ok(None);
            }
            let open = Open::new(self.window)?;
            trace("restore-open", self.window);
            // Check while holding the clipboard lock, preventing a user copy
            // between the sequence check and EmptyClipboard as well.
            if !self.still_owned() {
                self.owned_sequence = None;
                return Ok(None);
            }
            if unsafe { EmptyClipboard() } == 0 {
                return Err(io::Error::last_os_error());
            }
            self.publishing = true;
            self.owned_sequence = None;
            for saved in &self.saved {
                // Keep the independent backup until the whole restore succeeds,
                // allowing Drop to retry after a partial manual restore failure.
                let mut copy = SavedFormat {
                    format: saved.format,
                    handle: unsafe { OleDuplicateData(saved.handle, saved.format as u16, 0) },
                };
                if copy.handle.is_null() {
                    return Err(io::Error::other("clipboard snapshot restore copy failed"));
                }
                if unsafe { SetClipboardData(saved.format, copy.handle) }.is_null() {
                    return Err(io::Error::other("clipboard snapshot restore failed"));
                }
                copy.handle = std::ptr::null_mut();
            }
            trace("restore-set-before-close", self.window);
            open.close()?;
            trace("restore-closed", self.window);
            match self.observe_publication() {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(None),
                result => result?,
            }
            let restored = self.owned_sequence;
            self.owned_sequence = None;
            Ok(restored)
        }
    }
    impl Drop for Clipboard {
        fn drop(&mut self) {
            if self.restore().is_err() {
                eprintln!("CLIPBOARD_RESTORE_FAILED: saved clipboard could not be fully restored");
            }
            if !self.window.is_null() {
                unsafe {
                    DestroyWindow(self.window);
                }
            }
        }
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetProcessWindowStation() -> *mut c_void;
        fn SetProcessWindowStation(station: *mut c_void) -> i32;
        fn CreateWindowStationW(
            name: *const u16,
            flags: u32,
            access: u32,
            security: *mut c_void,
        ) -> *mut c_void;
        fn CloseWindowStation(station: *mut c_void) -> i32;
        fn GetThreadDesktop(thread: u32) -> *mut c_void;
        fn SetThreadDesktop(desktop: *mut c_void) -> i32;
        fn CreateDesktopW(
            name: *const u16,
            device: *const u16,
            mode: *mut c_void,
            flags: u32,
            access: u32,
            security: *mut c_void,
        ) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
        fn GetUserObjectInformationW(
            object: *mut c_void,
            index: i32,
            data: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    struct IsolatedStation {
        original_station: *mut c_void,
        original_desktop: *mut c_void,
        station: *mut c_void,
        desktop: *mut c_void,
        active: bool,
    }
    impl IsolatedStation {
        fn enter() -> io::Result<Self> {
            let mut isolation = Self {
                original_station: unsafe { GetProcessWindowStation() },
                original_desktop: unsafe { GetThreadDesktop(GetCurrentThreadId()) },
                station: std::ptr::null_mut(),
                desktop: std::ptr::null_mut(),
                active: false,
            };
            let name = format!("CodeNessClipboardSentinel-{}", std::process::id());
            let wide = name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect::<Vec<_>>();
            isolation.station = unsafe {
                CreateWindowStationW(wide.as_ptr(), 0, 0x000f_037f, std::ptr::null_mut())
            };
            if isolation.station.is_null() {
                return Err(io::Error::last_os_error());
            }
            if unsafe { SetProcessWindowStation(isolation.station) } == 0 {
                return Err(io::Error::last_os_error());
            }
            isolation.active = true;
            let desktop = "sentinel\0".encode_utf16().collect::<Vec<_>>();
            isolation.desktop = unsafe {
                CreateDesktopW(
                    desktop.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    0,
                    0x000f_01ff,
                    std::ptr::null_mut(),
                )
            };
            if isolation.desktop.is_null() {
                return Err(io::Error::last_os_error());
            }
            if unsafe { SetThreadDesktop(isolation.desktop) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut actual_name = [0_u16; 160];
            let mut needed = 0;
            if unsafe {
                GetUserObjectInformationW(
                    GetProcessWindowStation(),
                    2,
                    actual_name.as_mut_ptr().cast(),
                    std::mem::size_of_val(&actual_name) as u32,
                    &mut needed,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let end = actual_name.iter().position(|unit| *unit == 0).unwrap();
            if String::from_utf16_lossy(&actual_name[..end]) != name
                || unsafe { GetThreadDesktop(GetCurrentThreadId()) } != isolation.desktop
            {
                return Err(io::Error::other(
                    "private clipboard station/desktop verification failed",
                ));
            }
            eprintln!("CLIPBOARD_ISOLATION_READY station={name} desktop=verified");
            Ok(isolation)
        }

        fn restore(&mut self) -> io::Result<()> {
            if self.active {
                // SetThreadDesktop's target must belong to the process's
                // current station. Restore that station first.
                if unsafe { SetProcessWindowStation(self.original_station) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if unsafe { SetThreadDesktop(self.original_desktop) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.active = false;
            }
            if !self.desktop.is_null() {
                if unsafe { CloseDesktop(self.desktop) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.desktop = std::ptr::null_mut();
            }
            if !self.station.is_null() {
                if unsafe { CloseWindowStation(self.station) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.station = std::ptr::null_mut();
            }
            Ok(())
        }
    }
    impl Drop for IsolatedStation {
        fn drop(&mut self) {
            if let Err(error) = self.restore() {
                eprintln!("CLIPBOARD_ISOLATION_RESTORE_FAILED: {error}");
            }
        }
    }

    fn isolated_test(name: &str, test: impl FnOnce()) {
        if std::env::var("CODENESS_CLIPBOARD_SENTINEL_CHILD")
            .ok()
            .as_deref()
            == Some(name)
        {
            let mut isolation = match IsolatedStation::enter() {
                Ok(isolation) => isolation,
                Err(error) => {
                    eprintln!(
                        "SKIP_UNAVAILABLE_CLIPBOARD: {name}: private isolation unavailable: {error}"
                    );
                    return;
                }
            };
            test();
            isolation
                .restore()
                .expect("private clipboard station restoration failed");
            eprintln!("CLIPBOARD_ACCEPTANCE_EXECUTED: {name}");
            return;
        }
        // Window-station selection is process-global. Use a dedicated exact
        // test subprocess, never another thread beside concurrent TUI tests.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("clipboard_fixture::{name}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env("CODENESS_CLIPBOARD_SENTINEL_CHILD", name)
            .output()
            .expect("start isolated clipboard sentinel child");
        let output = String::from_utf8_lossy(&child.stdout).into_owned()
            + &String::from_utf8_lossy(&child.stderr);
        eprint!("{output}");
        assert!(
            child.status.success(),
            "isolated clipboard sentinel child failed: {}",
            child.status
        );
        assert!(
            !output.contains("CLIPBOARD_ISOLATION_RESTORE_FAILED:"),
            "private station restoration failed"
        );
        assert!(
            !output.contains("CLIPBOARD_RESTORE_FAILED:"),
            "clipboard fixture restoration failed"
        );
        if output.contains("SKIP_UNAVAILABLE_CLIPBOARD:") {
            return;
        }
        assert!(
            output.contains("CLIPBOARD_ISOLATION_READY"),
            "sentinel child did not verify isolation"
        );
        assert!(
            output.contains(&format!("CLIPBOARD_ACCEPTANCE_EXECUTED: {name}")),
            "sentinel child did not execute its assertions"
        );
    }

    struct Actor(*mut c_void);
    impl Actor {
        fn new() -> Self {
            Self(window().unwrap())
        }
        fn copy(&self, text: &str, binary: Option<(u32, &[u8])>) {
            let open = Open::new(self.0).unwrap();
            assert_ne!(unsafe { EmptyClipboard() }, 0);
            let bytes = text
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_ne_bytes)
                .collect::<Vec<_>>();
            let mut data = memory(&bytes).unwrap();
            assert!(!unsafe { SetClipboardData(13, data.handle) }.is_null());
            data.handle = std::ptr::null_mut();
            if let Some((format, bytes)) = binary {
                let mut data = memory(bytes).unwrap();
                assert!(!unsafe { SetClipboardData(format, data.handle) }.is_null());
                data.handle = std::ptr::null_mut();
            }
            trace("actor-set-before-close", self.0);
            open.close().unwrap();
            trace("actor-copy-closed", self.0);
        }
    }
    impl Drop for Actor {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    fn sentinel_bytes(format: u32) -> Vec<u8> {
        let _open = Open::new(std::ptr::null_mut()).unwrap();
        unsafe {
            let handle = GetClipboardData(format);
            assert!(!handle.is_null(), "sentinel clipboard format absent");
            let pointer = GlobalLock(handle);
            assert!(
                !pointer.is_null(),
                "sentinel clipboard format could not be locked"
            );
            let bytes =
                std::slice::from_raw_parts(pointer.cast::<u8>(), GlobalSize(handle)).to_vec();
            GlobalUnlock(handle);
            bytes
        }
    }

    #[test]
    fn clipboard_fixture_deep_copy_preserves_unicode_and_registered_binary_formats() {
        isolated_test(
            "clipboard_fixture_deep_copy_preserves_unicode_and_registered_binary_formats",
            || {
                let actor = Actor::new();
                let name = "CodeNess clipboard acceptance sentinel\0"
                    .encode_utf16()
                    .collect::<Vec<_>>();
                let format = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
                assert_ne!(format, 0);
                actor.copy(
                    "clipboard fixture sentinel 甲👩‍💻",
                    Some((format, b"\x00\xff\x01binary\x00sentinel")),
                );
                let text_before = sentinel_bytes(13);
                let binary_before = sentinel_bytes(format);
                let mut fixture = Clipboard::replace("temporary acceptance clipboard").unwrap();
                assert!(
                    fixture.still_owned(),
                    "published fixture ownership was lost"
                );
                assert!(
                    fixture.restore().unwrap().is_some(),
                    "sentinel restoration lost ownership"
                );
                let restored_sequence = unsafe { GetClipboardSequenceNumber() };
                assert!(!fixture.publishing);
                assert_eq!(fixture.owned_sequence, None);
                assert_eq!(
                    fixture.restore().unwrap(),
                    None,
                    "successful restore must be idempotent"
                );
                assert_eq!(
                    unsafe { GetClipboardSequenceNumber() },
                    restored_sequence,
                    "a repeated restore modified the clipboard"
                );
                assert!(
                    sentinel_bytes(13) == text_before,
                    "Unicode sentinel failed to restore"
                );
                assert!(
                    sentinel_bytes(format) == binary_before,
                    "binary sentinel failed to restore"
                );
            },
        );
    }

    #[test]
    fn clipboard_fixture_external_copy_wins_during_publication_and_before_drop() {
        isolated_test(
            "clipboard_fixture_external_copy_wins_during_publication_and_before_drop",
            || {
                let actor = Actor::new();
                actor.copy("original sentinel", None);
                let external = Actor::new();
                let result = Clipboard::replace_after_close("fixture sentinel", || {
                    external.copy("external copy during publication", None);
                });
                assert!(
                    matches!(result, Err(ref error) if error.kind() == io::ErrorKind::Interrupted),
                    "an external publication owner was adopted"
                );
                assert_eq!(unsafe { GetClipboardOwner() }, external.0);
                let expected = sentinel_bytes(13);
                let seq = unsafe { GetClipboardSequenceNumber() };
                assert!(!expected.is_empty());
                assert_eq!(unsafe { GetClipboardSequenceNumber() }, seq);

                let fixture = Clipboard::replace("published fixture sentinel").unwrap();
                assert!(fixture.still_owned());
                external.copy("external copy after publication", None);
                let expected = sentinel_bytes(13);
                let seq = unsafe { GetClipboardSequenceNumber() };
                drop(fixture);
                assert_eq!(
                    unsafe { GetClipboardOwner() },
                    external.0,
                    "Drop took the external owner's clipboard"
                );
                assert_eq!(
                    unsafe { GetClipboardSequenceNumber() },
                    seq,
                    "Drop modified the external clipboard sequence"
                );
                assert!(
                    sentinel_bytes(13) == expected,
                    "Drop overwrote external clipboard bytes"
                );
            },
        );
    }
}
/// A modal's temporary VT-input lease must leave the main composer's native
/// key modifiers intact. This real ConPTY record retains Shift on Return.
#[test]
fn shift_enter_keeps_native_modifiers_and_waits_for_a_separate_submit() {
    const FIRST: &str = "native ShiftEnter first";
    const SECOND: &str = "native second line";
    const REPLY: &str = "native modified Enter accepted";
    let (cwd, config) = trusted_tui_scratch("native-shift-enter");
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let size = PtySize::new(100, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address, "--tools", ""],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(
        &mut session,
        "default composer ready for native ShiftEnter",
        |view| view.contains(PROMPT_FOOTER),
    );
    // OpenConsole's Win32-input sequence synthesizes an actual INPUT_RECORD:
    // Vk=RETURN, scan=28, Unicode=CR, down=1, state=SHIFT(0x10), repeat=1.
    session
        .write_input(format!("{FIRST}\x1b[13;28;13;1;16;1_{SECOND}!").as_bytes())
        .unwrap();
    let edited = format!("{SECOND}!");
    capture.wait(
        &mut session,
        "native ShiftEnter inserts an editable newline",
        |view| composer_footer_visible(view) && draft_lines(view, '❯', &[FIRST, &edited]),
    );
    assert_no_prompt_request(&provider, "after native ShiftEnter and the edit barrier");
    session.write_input(b"\r").unwrap();
    let request = provider.next_request(
        &mut session,
        &mut capture.bytes,
        "separate Enter after native ShiftEnter",
    );
    assert_wire_user_turns(&request, &[&format!("{FIRST}\n{edited}")]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after native ShiftEnter submission");
}

/// Exercise the real clipboard snapshot path without F6 or bracket framing.
/// A later edit is the queue-processing barrier; only the separate Enter may
/// make the first provider request.
#[cfg(windows)]
#[test]
fn unframed_clipboard_paste_is_editable_in_the_default_composer() {
    const FIRST: &str = "unframed clipboard first";
    const SECOND: &str = "SECOND clipboard line";
    const REPLY: &str = "unframed clipboard accepted";
    let mut clipboard = match clipboard_fixture::Clipboard::set(&format!("{FIRST}\r\n{SECOND}")) {
        Ok(clipboard) => clipboard,
        Err(error) => {
            eprintln!(
                "SKIP_UNAVAILABLE_CLIPBOARD: unframed_clipboard_paste_is_editable_in_the_default_composer: {error}"
            );
            return;
        }
    };
    let (cwd, config) = trusted_tui_scratch("unframed-clipboard-paste");
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let size = PtySize::new(100, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address, "--tools", ""],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(
        &mut session,
        "default composer ready for unframed clipboard",
        |view| view.contains(PROMPT_FOOTER),
    );
    assert!(
        clipboard.still_owned(),
        "clipboard changed before the acceptance input"
    );
    session
        .write_input(format!("{FIRST}\r\n{SECOND}!").as_bytes())
        .unwrap();
    let edited = format!("{SECOND}!");
    capture.wait(
        &mut session,
        "unframed clipboard remains editable without F6",
        |view| composer_footer_visible(view) && draft_lines(view, '❯', &[FIRST, &edited]),
    );
    assert_no_prompt_request(&provider, "after unframed clipboard paste and edit");
    assert!(
        clipboard.still_owned(),
        "clipboard changed while the snapshot path was under test"
    );
    session.write_input(b"\r").unwrap();
    let request = provider.next_request(
        &mut session,
        &mut capture.bytes,
        "explicit Enter after unframed clipboard paste",
    );
    assert_wire_user_turns(&request, &[&format!("{FIRST}\n{edited}")]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after the unframed clipboard turn");
    clipboard
        .restore()
        .expect("acceptance clipboard restoration failed");
    drop(clipboard);
    eprintln!(
        "CLIPBOARD_ACCEPTANCE_EXECUTED: unframed_clipboard_paste_is_editable_in_the_default_composer"
    );
}

/// Inject an actual SGR right-button event while mouse capture is enabled.
/// The only provider request is allowed after the user separately presses Enter.
#[cfg(windows)]
#[test]
fn right_click_clipboard_paste_waits_for_explicit_enter() {
    const FIRST: &str = "right click first line";
    const SECOND: &str = "right click second line";
    const REPLY: &str = "right click submitted once";
    let mut clipboard = match clipboard_fixture::Clipboard::set(&format!("{FIRST}\r\n{SECOND}")) {
        Ok(clipboard) => clipboard,
        Err(error) => {
            eprintln!(
                "SKIP_UNAVAILABLE_CLIPBOARD: right_click_clipboard_paste_waits_for_explicit_enter: {error}"
            );
            return;
        }
    };
    let (cwd, config) = trusted_tui_scratch("right-click-clipboard-paste");
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let size = PtySize::new(100, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address, "--tools", ""],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
            ("CLAUDE_CODE_NO_FLICKER", "1"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(
        &mut session,
        "default composer ready for right-click paste",
        |view| view.contains(PROMPT_FOOTER),
    );
    assert!(
        clipboard.still_owned(),
        "paste clipboard changed before click"
    );

    // SGR 1006 right-button press: crossterm reports MouseEventKind::Down(Right)
    // while the TUI owns mouse capture. The production handler reads the local
    // Windows clipboard once and routes Event::Paste through the composer.
    session.write_input(b"\x1b[<2;10;5M").unwrap();
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "right-click paste remains editable", |view| {
        composer_footer_visible(view) && draft_lines(view, '❯', &[FIRST, &format!("{SECOND}!")])
    });
    assert_no_prompt_request(&provider, "after right-click paste and edit");
    assert!(
        clipboard.still_owned(),
        "paste clipboard changed while editing"
    );

    session.write_input(b"\r").unwrap();
    let request = provider.next_request(
        &mut session,
        &mut capture.bytes,
        "explicit Enter after right-click paste",
    );
    assert_wire_user_turns(&request, &[&format!("{FIRST}\n{SECOND}!")]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after right-click paste was submitted");
    clipboard
        .restore()
        .expect("right-click acceptance clipboard restoration failed");
    drop(clipboard);
    eprintln!(
        "RIGHT_CLICK_ACCEPTANCE_EXECUTED: right_click_clipboard_paste_waits_for_explicit_enter"
    );
}
/// A startup non-text modal uses the same input broker as the later composer.
/// Down is an observable input barrier after the paste: a retained approval
/// frame with the second server focused proves the pasted CRLF did not confirm.
#[test]
fn nontext_modal_paste_stays_editable_after_startup_mcp_rejection() {
    const FIRST: &str = "keep the startup paste";
    const SECOND: &str = "editable after rejection";
    const REPLY: &str = "deferred startup paste accepted";
    const ALPHA: &str = "nontext-modal-alpha";
    const BETA: &str = "nontext-modal-beta";
    let (cwd, config) = trusted_tui_scratch("nontext-modal-paste");
    let markers = [
        cwd.join("alpha-spawned.jsonl"),
        cwd.join("beta-spawned.jsonl"),
    ];
    let mut servers = serde_json::Map::new();
    for (name, marker) in [ALPHA, BETA].into_iter().zip(&markers) {
        servers.insert(
            name.to_owned(),
            serde_json::json!({
                "command": "python",
                "args": trust_probe_args(marker),
            }),
        );
    }
    std::fs::write(
        cwd.join(".mcp.json"),
        serde_json::json!({"mcpServers": servers}).to_string(),
    )
    .expect("project MCP approvals fixture");
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let size = PtySize::new(100, 30).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--base-url", &provider.address, "--tools", ""],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "startup project MCP multiselect", |view| {
        view.contains("2 new MCP servers found in .mcp.json")
            && view.contains("Esc reject all")
            && view
                .lines()
                .any(|row| row.trim_start() == format!("❯ ✔ {ALPHA}"))
    });
    assert!(
        markers.iter().all(|marker| !marker.exists()),
        "an unapproved MCP server started"
    );
    assert_no_prompt_request(&provider, "before the startup modal received input");

    session
        .write_input(format!("\x1b[200~{FIRST}\r\n{SECOND}\x1b[201~\x1b[B").as_bytes())
        .unwrap();
    capture.wait(
        &mut session,
        "Down after paste still belongs to the approval modal",
        |view| {
            view.contains("2 new MCP servers found in .mcp.json")
                && view
                    .lines()
                    .any(|row| row.trim_start() == format!("❯ ✔ {BETA}"))
                && !view.contains(PROMPT_FOOTER)
        },
    );
    assert!(
        markers.iter().all(|marker| !marker.exists()),
        "pasted CRLF approved an MCP server"
    );
    assert_no_prompt_request(&provider, "after paste and the modal input barrier");

    session.write_input(b"\x1b").unwrap();
    capture.wait(
        &mut session,
        "rejected MCP dialog returns the deferred draft",
        |view| composer_footer_visible(view) && draft_lines(view, '❯', &[FIRST, SECOND]),
    );
    let settings_path = cwd.join(".claude/settings.local.json");
    let settings: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&settings_path).expect("MCP rejection must be persisted"),
    )
    .unwrap();
    assert_eq!(
        settings["disabledMcpjsonServers"],
        serde_json::json!([ALPHA, BETA])
    );
    assert!(
        settings["enabledMcpjsonServers"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "pasted input granted approval: {settings}"
    );
    assert_ne!(
        settings["enableAllProjectMcpServers"],
        serde_json::json!(true)
    );
    assert!(
        markers.iter().all(|marker| !marker.exists()),
        "a rejected MCP server started"
    );
    assert_no_prompt_request(&provider, "after Escape returned the deferred draft");

    session.write_input(b"!").unwrap();
    let edited_second = format!("{SECOND}!");
    capture.wait(
        &mut session,
        "deferred startup paste remains editable",
        |view| composer_footer_visible(view) && draft_lines(view, '❯', &[FIRST, &edited_second]),
    );
    assert_no_prompt_request(&provider, "after editing and before physical Enter");
    session.write_input(b"\r").unwrap();
    let request = provider.next_request(
        &mut session,
        &mut capture.bytes,
        "explicitly sending the deferred startup paste",
    );
    let prompt = format!("{FIRST}\n{edited_second}");
    assert_wire_user_turns(&request, &[&prompt]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after the deferred startup paste and clean exit");
    assert!(
        markers.iter().all(|marker| !marker.exists()),
        "a rejected MCP server started later"
    );
}

#[test]
fn idle_f6_multiline_paste_submits_one_exact_turn_only_after_leaving_the_mode() {
    const FIRST: &str = "alpha  甲?";
    const SECOND: &str = "beta  乙";
    const REPLY: &str = "idle multiline accepted";
    let provider = ScriptedProvider::start(vec![assistant_text(REPLY)]);
    let (mut session, mut capture, record) = multiline_fixture("multiline-idle", &provider.address);
    session.write_input(F6).unwrap();
    capture.wait(&mut session, "F6 entered multiline", |v| {
        v.contains(MULTILINE_HINT)
    });
    let paste = format!("\x1b[200~{FIRST}\r\n{SECOND}\x1b[201~");
    session.write_input(paste.as_bytes()).unwrap();
    capture.wait(&mut session, "both pasted lines in multiline editor", |v| {
        v.contains(MULTILINE_HINT) && draft_lines(v, '❯', &[FIRST, SECOND])
    });
    assert_no_prompt_request(&provider, "after bracketed paste");

    session.write_input(b"\rtail").unwrap();
    capture.wait(&mut session, "plain Enter inserted a third line", |v| {
        v.contains(MULTILINE_HINT) && draft_lines(v, '❯', &[FIRST, SECOND, "tail"])
    });
    assert_no_prompt_request(&provider, "after multiline Enter");
    session.write_input(F6).unwrap();
    capture.wait(&mut session, "F6 left multiline without submitting", |v| {
        !v.contains(MULTILINE_HINT) && draft_lines(v, '❯', &[FIRST, SECOND, "tail"])
    });
    assert_no_prompt_request(&provider, "after leaving with F6");

    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "editable draft after F6", |v| {
        !v.contains(MULTILINE_HINT) && draft_lines(v, '❯', &[FIRST, SECOND, "tail!"])
    });
    assert_no_prompt_request(&provider, "before explicit submit");
    session.write_input(b"\r").unwrap();
    let prompt = format!("{FIRST}\n{SECOND}\ntail!");
    let request = provider.next_request(&mut session, &mut capture.bytes, "submitting idle draft");
    assert_wire_user_turns(&request, &[&prompt]);
    wait_for_multiline_reply(&mut session, &mut capture, REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    assert_no_prompt_request(&provider, "after the idle session exited");
    assert_saved_turns(&record, &[("user", &prompt), ("assistant", REPLY)]);
}

#[test]
fn busy_f6_multiline_draft_folds_into_the_idle_editor_without_auto_submitting() {
    const QUESTION: &str = "hold the first turn";
    const FIRST: &str = "alpha  甲?";
    const SECOND: &str = "beta  乙";
    const NEXT_REPLY: &str = "follow-up multiline accepted";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let delayed =
        DelayedSseProvider::on_listener(listener.try_clone().unwrap(), "SSE opening", " complete");
    let (mut session, mut capture, record) = multiline_fixture("multiline-fold", &delayed.address);
    session
        .write_input(format!("{QUESTION}\r").as_bytes())
        .unwrap();
    capture.wait(&mut session, "in-flight first SSE chunk", |v| {
        v.contains("SSE opening") && !v.contains("SSE opening complete")
    });
    let opening = delayed
        .requests
        .recv_timeout(Duration::from_secs(1))
        .unwrap();
    assert_wire_user_turns(&opening, &[QUESTION]);
    let follow = ScriptedProvider::on_listener(listener, vec![assistant_text(NEXT_REPLY)]);

    session.write_input(F6).unwrap();
    capture.wait(&mut session, "F6 entered busy multiline", |v| {
        v.contains(MULTILINE_HINT)
    });
    let paste = format!("\x1b[200~{FIRST}\r\n{SECOND}\x1b[201~");
    session.write_input(paste.as_bytes()).unwrap();
    capture.wait(&mut session, "pasted draft held while streaming", |v| {
        v.contains(MULTILINE_HINT) && draft_lines(v, '❯', &[FIRST, SECOND])
    });
    assert_no_prompt_request(&follow, "after paste while SSE was held");
    session.write_input(b"\rbusy-tail").unwrap();
    capture.wait(
        &mut session,
        "busy Enter inserted a line, not a queued prompt",
        |v| v.contains(MULTILINE_HINT) && v.lines().any(|row| row.trim_start() == "busy-tail"),
    );
    assert_no_prompt_request(&follow, "after busy Enter");
    delayed.release_final();
    capture.wait(
        &mut session,
        "multiline mode and draft returned to idle",
        |v| {
            v.contains("SSE opening complete")
                && v.contains(MULTILINE_HINT)
                && draft_lines(v, '❯', &[FIRST, SECOND, "busy-tail"])
        },
    );
    assert_no_prompt_request(&follow, "after the busy-to-idle fold");
    session.write_input(b"\ridle-tail").unwrap();
    capture.wait(&mut session, "Enter still edits the folded draft", |v| {
        v.contains(MULTILINE_HINT)
            && draft_lines(v, '❯', &[FIRST, SECOND, "busy-tail", "idle-tail"])
    });
    assert_no_prompt_request(&follow, "after editing the folded draft");
    session.write_input(b"\x1b").unwrap();
    capture.wait(&mut session, "Esc preserved the folded draft", |v| {
        !v.contains(MULTILINE_HINT)
            && draft_lines(v, '❯', &[FIRST, SECOND, "busy-tail", "idle-tail"])
    });
    assert_no_prompt_request(&follow, "after leaving with Esc");
    session.write_input(b"!").unwrap();
    capture.wait(&mut session, "edited after Esc", |v| {
        !v.contains(MULTILINE_HINT)
            && draft_lines(v, '❯', &[FIRST, SECOND, "busy-tail", "idle-tail!"])
    });
    assert_no_prompt_request(&follow, "before explicit follow-up submit");

    session.write_input(b"\r").unwrap();
    let prompt = format!("{FIRST}\n{SECOND}\nbusy-tail\nidle-tail!");
    let body = follow.next_request(&mut session, &mut capture.bytes, "submitting folded draft");
    assert_wire_user_turns(&body, &[QUESTION, &prompt]);
    wait_for_multiline_reply(&mut session, &mut capture, NEXT_REPLY);
    let (output, code) = quit_with_exit_command(&mut session, capture.bytes);
    assert_eq!(code, 0, "{}", sample(&output));
    delayed.assert_server_ok();
    assert_no_prompt_request(&follow, "after the folded session exited");
    assert_saved_turns(
        &record,
        &[
            ("user", QUESTION),
            ("assistant", "SSE opening complete"),
            ("user", &prompt),
            ("assistant", NEXT_REPLY),
        ],
    );
}

/// Two single-select questions, answered by digits: the first digit advances to
/// the second question, the second digit reaches the review screen, and Enter
/// submits. That is the digit + Enter path, not the single-question
/// auto-submit shortcut.
#[test]
fn ask_user_question_digits_and_enter_return_the_answers_to_the_model() {
    let (cwd, config) = trusted_tui_scratch("ask-user-question");
    let provider = ScriptedProvider::start(vec![
        tool_use(
            "tu-ask",
            "AskUserQuestion",
            serde_json::json!({
                "questions": [
                    {
                        "question": "Which database should the lane use?",
                        "header": "Database",
                        "multiSelect": false,
                        "options": [
                            {"label": "SQLite", "description": "A local file"},
                            {"label": "Postgres", "description": "A server"}
                        ]
                    },
                    {
                        "question": "Which migration should the lane run?",
                        "header": "Migration",
                        "multiSelect": false,
                        "options": [
                            {"label": "Inline", "description": "Apply in this turn"},
                            {"label": "Separate", "description": "Hand off to a job"}
                        ]
                    }
                ]
            }),
        ),
        assistant_text("answers received"),
    ]);
    let address = provider.address.clone();
    let env = [
        ("CODENESS_BASE_URL", address.as_str()),
        ("ANTHROPIC_BASE_URL", address.as_str()),
        ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
    ];
    let mut session = spawn_tui(
        &cwd,
        &config,
        &["--base-url", &address, "--allowed-tools", "AskUserQuestion"],
        &env,
    );
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes).contains(PROMPT_FOOTER),
        ),
        "the question fixture never reached the prompt; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"ask the lane which database and migration to use\r")
        .expect("submit a prompt that the scripted model answers with a tool call");
    let first = provider.next_request(&mut session, &mut relayed, "opening the question dialog");
    assert!(
        String::from_utf8_lossy(&first).contains("AskUserQuestion"),
        "the turn never advertised the tool: {}",
        sample(&first)
    );

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_text(bytes).contains("> 1. Yes"),
        ),
        "the question approval never offered a one-time Yes; screen:\n{}",
        screen_view(&relayed)
    );
    session
        .write_input(b"\r")
        .expect("allow the question tool for this call");

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(60),
            |bytes| {
                let text = screen_text(bytes);
                text.contains("Which database should the lane use?")
                    && text.contains("Postgres")
                    && text.contains("SQLite")
            }
        ),
        "the question dialog never painted its first question and options; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"2")
        .expect("digit 2 picks Postgres and advances");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains("Which migration should the lane run?") }
        ),
        "the second question never painted after the first digit; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"1")
        .expect("digit 1 picks Inline and reaches the review screen");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains("Review your answers") }
        ),
        "the review screen never painted; relayed={}",
        sample(&relayed)
    );
    session
        .write_input(b"\r")
        .expect("Enter submits the reviewed answers");

    let second = provider.next_request(
        &mut session,
        &mut relayed,
        "submitting the reviewed answers",
    );
    let body = String::from_utf8_lossy(&second);
    assert!(
        body.contains("Postgres") && body.contains("Inline"),
        "the tool result did not carry both answers back to the model: {}",
        sample(&second)
    );
    assert!(
        body.contains("Which database should the lane use?")
            && body.contains("Which migration should the lane run?"),
        "the tool result dropped the questions: {}",
        sample(&second)
    );
    assert!(
        !body.contains("user declined to answer questions"),
        "the answer path was reported as a cancellation: {}",
        sample(&second)
    );

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(60),
            |bytes| { screen_text(bytes).contains("answers received") }
        ),
        "the final assistant text never printed after the tool result; relayed={}",
        sample(&relayed)
    );
    // The dialog is gone and the prompt is live again: `/exit` must take the
    // idle slash path. A dialog that never gave the keyboard back would
    // swallow the command and time out here.
    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    let text = screen_text(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
    assert!(
        !text.contains("panicked at"),
        "the question dialog panicked; relayed={}",
        sample(&bytes)
    );
    assert!(
        text.contains("answers received"),
        "the turn's final text is missing from the relay; relayed={}",
        sample(&bytes)
    );
}
/// The server-initiated form: `tests/mcp_stdio_fixture.py` in `elicitation`
/// mode answers the first `tools/call` with an `elicitation/create` request and
/// echoes the client's real answer into the tool result. The test proves the
/// title/field painted, that Accept refuses an empty required field with the
/// legacy error text, and that Esc cancels without taking the process down.
#[test]
fn mcp_elicitation_form_paints_errors_and_escapes_to_cancel() {
    let (cwd, config) = trusted_tui_scratch("mcp-elicitation");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_stdio_fixture.py");
    let log = cwd.join("elicitation.log");
    let mcp_config = cwd.join("mcp.json");
    std::fs::write(
        &mcp_config,
        serde_json::json!({"mcpServers": {"fixture": {
            "command": "python",
            "args": [
                fixture.to_string_lossy(),
                "elicitation",
                "fixture",
                log.to_string_lossy()
            ]
        }}})
        .to_string(),
    )
    .expect("the MCP fixture declaration is written");

    let provider = ScriptedProvider::start(vec![
        tool_use(
            "tu-elicit",
            "mcp__fixture__fixture_echo",
            serde_json::json!({"value": "first"}),
        ),
        assistant_text("elicitation handled"),
    ]);
    let address = provider.address.clone();
    let env = [
        ("CODENESS_BASE_URL", address.as_str()),
        ("ANTHROPIC_BASE_URL", address.as_str()),
        ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
    ];
    let mut session = spawn_tui(
        &cwd,
        &config,
        &[
            "--base-url",
            &address,
            "--mcp-config",
            mcp_config.to_str().expect("the fixture path is UTF-8"),
            "--strict-mcp-config",
            "--allowed-tools",
            "mcp__fixture__fixture_echo",
        ],
        &env,
    );
    let mut relayed = Vec::new();
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| screen_view(bytes).contains(PROMPT_FOOTER),
        ),
        "the elicitation fixture never reached the prompt; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"call the fixture tool\r")
        .expect("submit the prompt that calls the MCP tool");
    let first = provider.next_request(&mut session, &mut relayed, "opening the elicitation dialog");
    assert!(
        String::from_utf8_lossy(&first).contains("mcp__fixture__fixture_echo"),
        "the MCP tool was not advertised to the model: {}",
        sample(&first)
    );

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(60),
            |bytes| {
                let text = screen_text(bytes);
                text.contains("requests your input")
                    && text.contains("Please provide a value")
                    && text.contains("Value")
                    && text.contains("Decline")
            }
        ),
        "the elicitation form never painted its title, field and Decline button; relayed={}",
        sample(&relayed)
    );

    // Field -> Accept, then Accept on an empty required field.
    session
        .write_input(b"\r")
        .expect("Enter advances to Accept");
    session
        .write_input(b"\r")
        .expect("Enter on Accept is refused while the field is empty");
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(30),
            |bytes| { screen_text(bytes).contains("This field is required") }
        ),
        "the required-field error never painted; relayed={}",
        sample(&relayed)
    );

    session
        .write_input(b"\x1b")
        .expect("Esc cancels the elicitation");
    let second = provider.next_request(
        &mut session,
        &mut relayed,
        "returning the cancelled elicitation",
    );
    let body = String::from_utf8_lossy(&second);
    assert!(
        body.contains("cancel"),
        "the cancelled elicitation never reached the tool result: {}",
        sample(&second)
    );
    assert!(
        !body.contains("panicked at"),
        "the elicitation dialog panicked inside the tool result: {}",
        sample(&second)
    );

    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(60),
            |bytes| { screen_text(bytes).contains("elicitation handled") }
        ),
        "the final assistant text never printed after the cancellation; relayed={}",
        sample(&relayed)
    );
    assert!(
        pump_until(
            &mut session,
            &mut relayed,
            Duration::from_secs(60),
            |bytes| { screen_text(bytes).contains(PROMPT_FOOTER) }
        ),
        "the prompt footer never returned after the elicitation; relayed={}",
        sample(&relayed)
    );
    // Esc cancelled the form and the prompt is live again; `/exit` must take the
    // same shutdown path the idle prompt uses. A dialog that never released the
    // keyboard would eat the typed command and time out here.
    let (bytes, code) = quit_with_exit_command(&mut session, relayed);
    let text = screen_text(&bytes);
    assert_eq!(code, 0, "relayed={}", sample(&bytes));
    assert!(
        !text.contains("panicked at"),
        "the elicitation dialog panicked; relayed={}",
        sample(&bytes)
    );
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        logged.contains("\"action\": \"cancel\""),
        "the fixture never observed the cancel answer: {logged}"
    );
}

// ---------------------------------------------------------------------------
// W3: `/plan <description>` queues the description as the next prompt.
//
// `plan.tsx:83-90` answers `onDone('Enabled plan mode', { shouldQuery: true })`,
// so the description typed after `/plan` is not a second line of output — it is
// the next prompt. The TUI answers the enable arm in `handle_action`: it prints
// the legacy line and immediately submits the description as the next prompt
// (`plan.tsx:83-90`, `shouldQuery: true`). The shared `TurnQueue` is the
// transport, but the TUI drains it in the same submission and calls
// `Action::Prompt`, so a provider connection is the observable proof that the
// turn started.
//
// Both base URLs point at this loopback provider. Startup may make a model-list
// GET; only the real Messages POST can prove that the description was submitted.
// ---------------------------------------------------------------------------

#[test]
fn plan_description_is_submitted_immediately_through_the_pty() {
    const DESCRIPTION: &str = "build a tiny parser";
    let (cwd, config) = trusted_tui_scratch("plan-query");

    let provider = ScriptedProvider::start(vec![assistant_text("Plan received.")]);

    let mut session = spawn_tui(
        &cwd,
        &config,
        &[],
        &[
            ("ANTHROPIC_BASE_URL", provider.address.as_str()),
            ("CODENESS_BASE_URL", provider.address.as_str()),
            ("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION", "0"),
        ],
    );
    let mut relay = Vec::new();
    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            screen_text(bytes).contains(PROMPT_FOOTER)
        }),
        "the prompt footer never painted, so the TUI never owned the console; relayed={}",
        sample(&relay)
    );

    session
        .write_input(format!("/plan {DESCRIPTION}\r").as_bytes())
        .expect("submit `/plan` with a description");

    assert!(
        pump_until(&mut session, &mut relay, Duration::from_secs(30), |bytes| {
            screen_text(bytes).contains("Enabled plan mode")
        }),
        "the enable arm never printed the legacy line; relayed={}",
        sample(&relay)
    );

    let request = provider.next_request(&mut session, &mut relay, "the immediate plan turn");
    assert_wire_user_turns(&request, &[DESCRIPTION]);
    let _ = finish_killed(&mut session, relay);
}

/// True when one painted row is the live prompt carrying `text` verbatim and
/// *not* the original `/plan ...` line: the queued value is the description,
/// not the slash invocation. `screen_view` replays the frame, so this is the
/// row the editor shows now, not a fragment that scrolled past earlier.
fn prompt_row_holds(screen: &str, text: &str) -> bool {
    screen
        .lines()
        .any(|line| line.contains("codeness>") && line.contains(text) && !line.contains("/plan"))
}

#[test]
fn resizing_a_manually_scrolled_transcript_keeps_the_same_passage() {
    let content = (0..90)
        .map(|index| {
            if index < 30 {
                format!("{index:02} **{}**", "中文".repeat(19))
            } else {
                format!("record-{index:02}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (cwd, config) = trusted_tui_scratch("manual-reader-resize");
    let id = "e1234567-0000-4000-8000-000000000095";
    let record = seed_native_session(
        &config,
        &cwd,
        id,
        "reader resize",
        None,
        10,
        10,
        serde_json::json!([{"role":"user","content":"read"},{"role":"assistant","content":content}]),
    );
    let provider = ScriptedProvider::start(vec![]);
    let size = PtySize::new(100, 15).unwrap();
    let mut session = spawn_tui_at(
        &cwd,
        &cwd,
        &config,
        &["--resume", id, "--base-url", &provider.address],
        &[
            ("CODENESS_BASE_URL", &provider.address),
            ("ANTHROPIC_BASE_URL", &provider.address),
        ],
        size,
    );
    let mut capture = ResizeCapture::new(size);
    capture.wait(&mut session, "resumed composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    session.write_input(b"\x0f").unwrap();
    let last = capture.wait(&mut session, "tail of the transcript", |v| {
        v.contains("record-89")
    });
    let header = |view: &str| {
        view.lines()
            .enumerate()
            .filter_map(|(i, line)| line.contains("rows ").then_some(i))
            .last()
    };
    let previous_header = last.lines().nth(header(&last).unwrap()).unwrap();
    session.write_input(b"\x1b[5~").unwrap();
    let parked = capture.wait(&mut session, "previous transcript page", |v| {
        header(v).is_some_and(|index| v.lines().nth(index).unwrap() != previous_header)
            && !v.contains("record-89")
    });
    let passage = parked
        .lines()
        .nth(header(&parked).unwrap() + 1)
        .unwrap()
        .trim();
    assert!(passage.starts_with("record-"), "{parked}");
    for size in [
        PtySize::new(30, 15).unwrap(),
        PtySize::new(100, 15).unwrap(),
    ] {
        capture.resize(&mut session, size);
        capture.wait(&mut session, "top of the page after rewrapping", |view| {
            header(view)
                .and_then(|index| view.lines().nth(index + 1))
                .is_some_and(|row| row.trim() == passage)
        });
    }
    session.write_input(b"\x0f").unwrap();
    capture.wait(&mut session, "return to composer", |v| {
        v.contains(PROMPT_FOOTER)
    });
    let (bytes, status) = quit_with_double_ctrl_c(&mut session, capture.bytes);
    assert_eq!(status, 0, "{}", sample(&bytes));
    assert_no_prompt_request(&provider, "while resizing saved history");
    assert_saved_turns(&record, &[("user", "read"), ("assistant", &content)]);
}
