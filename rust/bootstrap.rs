//! Early dispatch and lifecycle bootstrap helpers.
//!
//! This module does not start services by itself. It classifies argv before
//! provider configuration, derives the Rust-native lifecycle directories, and
//! builds child invocations for a supervisor without loading the full CLI.

use std::env;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::lifecycle::{DaemonSupervisor, RemoteEndpoint, validate_lifecycle_id};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchTarget {
    Version,
    /// `--dump-system-prompt`: render the system prompt and exit.
    DumpSystemPrompt,
    /// `--chrome-native-host`: Chrome's native-messaging host. Bridges stdio
    /// length-prefixed frames (Chrome) to a socket server (local MCP clients),
    /// so it BINDS. See `chromeNativeHost.ts:110-235`.
    ChromeNativeHost,
    /// `--claude-in-chrome-mcp`: the in-process MCP server over stdio. Binds
    /// nothing — `mcpServer.ts:254` is a `StdioServerTransport` and the socket
    /// path is passed as CONFIG to a client, not listened on.
    ChromeMcp,
    ComputerUse,
    DaemonWorker,
    RemoteControl,
    Daemon,
    SessionUtility,
    Background,
    Template,
    EnvironmentRunner,
    SelfHostedRunner,
    Worktree,
    Update,
    Main,
}

impl DispatchTarget {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn is_long_running(self) -> bool {
        matches!(
            self,
            Self::DaemonWorker | Self::RemoteControl | Self::Daemon | Self::Background
        )
    }

    pub const fn command_name(self) -> Option<&'static str> {
        match self {
            Self::DaemonWorker => Some("daemon-worker"),
            Self::RemoteControl => Some("remote-control"),
            Self::Daemon => Some("daemon"),
            Self::Background => Some("background"),
            Self::Version
            | Self::DumpSystemPrompt
            | Self::ChromeNativeHost
            | Self::ChromeMcp
            | Self::ComputerUse
            | Self::SessionUtility
            | Self::Template
            | Self::EnvironmentRunner
            | Self::SelfHostedRunner
            | Self::Worktree
            | Self::Update
            | Self::Main => None,
        }
    }
}

/// The `--version` line printed by legacy's zero-import fast path
/// (`entrypoints/cli.tsx:40`): `${MACRO.VERSION} (CodeNess Legacy)`.
///
/// Legacy only takes that path when `--version` is the SOLE argument. With any
/// other token the request reaches commander's own `.version()` declaration
/// (`src/main.tsx:3814`), whose label is `${MACRO.VERSION} (Claude Code)`.
/// Both strings are measured; the split is the point.
pub fn version_line() -> String {
    format!("{} (CodeNess Legacy)", legacy_version())
}

/// The version line commander prints when the scan reaches the flag with other
/// arguments present (`src/main.tsx:3814`).
pub fn commander_version_line() -> String {
    format!("{} (Claude Code)", legacy_version())
}

/// The version line for `argv`, choosing legacy's fast-path spelling only for
/// the single-argument shape.
pub fn version_line_for(argv: &[String]) -> String {
    if argv.len() == 2 {
        version_line()
    } else {
        commander_version_line()
    }
}

/// `package.json`, embedded at compile time. Legacy derives its version from
/// the same file the same way — `src/bootstrapMacro.ts:1` imports it and
/// `:14` reads `pkg.legacyVersion ?? pkg.version`.
///
/// Embedding beats a literal or a `build.rs`: `package.json` is the one place
/// a release is bumped, `Cargo.toml` stays free to differ mid-migration, and
/// `include_str!` registers a real file dependency, so editing the version
/// recompiles instead of going stale.
const PACKAGE_JSON: &str = include_str!("../package.json");

/// The bare version label legacy prints, mirroring `pkg.legacyVersion ??
/// pkg.version` exactly. `package.json` — not `Cargo.toml` — is authoritative
/// here: `legacyVersion` is the field `bootstrapMacro.ts` prefers, the
/// fallback keeps the label defined if that field is dropped, and no legacy
/// path ever reads the Cargo version. Parsing the embedded text with the
/// crate's own JSON reader keeps this a faithful reading of the same file
/// rather than a second copy that can drift.
pub fn legacy_version() -> String {
    static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let pkg: serde_json::Value = serde_json::from_str(PACKAGE_JSON)
            .expect("package.json must parse; it is the source of the --version label");
        package_version(&pkg)
            .expect("package.json needs a string `legacyVersion` or `version` field")
            .to_owned()
    });
    VERSION.clone()
}

fn package_version(pkg: &serde_json::Value) -> Option<&str> {
    pkg.get("legacyVersion")
        .filter(|value| !value.is_null())
        .unwrap_or(&pkg["version"])
        .as_str()
}

/// Paths shared by daemon and background-session implementations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecyclePaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub lifecycle_dir: PathBuf,
    pub daemon_lease: PathBuf,
    pub background_dir: PathBuf,
}

impl LifecyclePaths {
    pub fn resolve() -> Result<Self> {
        let config_dir = crate::config::codeness_home()
            .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;
        Self::from_config_dir(config_dir)
    }

    pub fn from_config_dir(config_dir: impl Into<PathBuf>) -> Result<Self> {
        let config_dir = config_dir.into();
        let data_dir = config_dir.join("data");
        let lifecycle_dir = data_dir.join("lifecycle");
        Ok(Self {
            config_dir,
            data_dir,
            daemon_lease: lifecycle_dir.join("daemon.lock"),
            background_dir: lifecycle_dir.join("background"),
            lifecycle_dir,
        })
    }

    pub fn ensure(&self) -> Result<()> {
        std::fs::create_dir_all(&self.background_dir).with_context(|| {
            format!(
                "could not create lifecycle directory {}",
                self.background_dir.display()
            )
        })?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonWorkerSpec {
    pub kind: String,
    pub args: Vec<String>,
}

impl DaemonWorkerSpec {
    pub fn parse(argv: &[String]) -> Result<Self> {
        let value = argv
            .iter()
            .skip(1)
            .find_map(|argument| argument.strip_prefix("--daemon-worker="))
            .or_else(|| {
                // `position` is relative to the iterator after `skip(1)`, so the
                // flag itself sits at `index + 1` and its value at `index + 2`.
                argv.iter()
                    .skip(1)
                    .position(|argument| argument == "--daemon-worker")
                    .and_then(|index| argv.get(index + 2).map(String::as_str))
            })
            .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
            .context("--daemon-worker requires a worker kind")?;
        validate_lifecycle_id(value)?;
        Ok(Self {
            kind: value.to_owned(),
            args: argv.iter().skip(1).cloned().collect(),
        })
    }
}

/// Construct a child command using the current executable. The caller decides
/// stdout/stderr policy and owns the resulting child handle.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn child_command(target: DispatchTarget, args: &[String]) -> Result<Command> {
    let name = target
        .command_name()
        .context("dispatch target does not have a child command")?;
    let executable = env::current_exe().context("could not locate the codeness executable")?;
    let mut command = Command::new(executable);
    if target == DispatchTarget::DaemonWorker {
        command.arg("--daemon-worker");
    } else {
        command.arg(name);
    }
    command.args(args);
    Ok(command)
}

/// Acquire the daemon lease and return a supervisor ready to own worker PIDs.
/// The caller remains responsible for its event loop and calls `shutdown` on
/// cancellation or transport failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn daemon_supervisor(paths: &LifecyclePaths, kind: &str) -> Result<DaemonSupervisor> {
    paths.ensure()?;
    DaemonSupervisor::acquire(&paths.daemon_lease, kind)
}

/// Validate and normalize a remote-control destination before handing it to a
/// transport owner. Authentication and network I/O intentionally stay outside
/// this bootstrap layer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remote_endpoint(value: Option<&str>) -> Result<Option<RemoteEndpoint>> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(RemoteEndpoint::parse)
        .transpose()
}

/// Private supervisor invocation must be decoded before clap parses normal args.
/// Public callers must not accidentally treat this as a normal print request.
pub fn background_worker_args(argv: &[String]) -> Result<Option<(PathBuf, String, Vec<String>)>> {
    if argv.get(1).map(String::as_str) != Some("--lifecycle-background-worker") {
        return Ok(None);
    }
    let root = argv
        .get(2)
        .context("background worker requires a registry path")?;
    let id = argv.get(3).context("background worker requires an id")?;
    validate_lifecycle_id(id)?;
    if argv.get(4).map(String::as_str) != Some("--") {
        bail!("background worker requires -- before request arguments");
    }
    let args = argv[5..].to_vec();
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--bg" | "--background" | "--lifecycle-background-worker"
        ) || arg.starts_with("--bg=")
            || arg.starts_with("--background=")
    }) {
        bail!("background worker cannot recursively launch a background request");
    }
    Ok(Some((PathBuf::from(root), id.clone(), args)))
}

/// `--dump-system-prompt` renders the system prompt and exits. Legacy gates the
/// fast path behind a build feature; here it is always classified and the CLI
/// decides whether a prompt builder is available.
pub fn dump_system_prompt_requested(argv: &[String]) -> bool {
    argv.get(1).map(String::as_str) == Some("--dump-system-prompt")
}

/// Classifies service entry points before provider configuration is loaded.
///
/// Explicit subcommands take precedence; for mixed flags the legacy order is
/// background sessions, then the runner flags, then the tmux worktree path,
/// then update. Remote control is reached only through its subcommand
/// spellings: the dash-spelled `--remote`/`--remote-control`/`--rc` are
/// commander OPTIONS (`src/main.tsx:3871-3876`), not entry points, and must
/// reach the parser. No classification starts a service.
pub fn classify(argv: &[String]) -> DispatchTarget {
    if argv.len() == 2 && matches!(argv[1].as_str(), "--version" | "-v" | "-V") {
        return DispatchTarget::Version;
    }
    // Commander exits on `--version` wherever its one-pass scan reaches it,
    // before relation-level validation. `--tmux --version` must therefore print
    // the version (rc 0) although `--tmux` alone is refused; `--model
    // --version` stays a session because the token is that option's value.
    if crate::cli_args::version_requested(argv) {
        return DispatchTarget::Version;
    }
    if dump_system_prompt_requested(argv) {
        return DispatchTarget::DumpSystemPrompt;
    }

    let first = argv.get(1).map(String::as_str);
    match first {
        Some("--chrome-native-host") => {
            return DispatchTarget::ChromeNativeHost;
        }
        Some("--claude-in-chrome-mcp") => {
            return DispatchTarget::ChromeMcp;
        }
        Some("--computer-use-mcp") => return DispatchTarget::ComputerUse,
        Some("--daemon-worker") => return DispatchTarget::DaemonWorker,
        Some(value) if value.starts_with("--daemon-worker=") => {
            return DispatchTarget::DaemonWorker;
        }
        Some("remote-control" | "rc" | "remote" | "sync" | "bridge")
            if argv.get(2).map(String::as_str) != Some("connect") =>
        {
            return DispatchTarget::RemoteControl;
        }
        Some("daemon") | Some("--daemon") => return DispatchTarget::Daemon,
        Some("ps" | "logs" | "attach" | "kill") => return DispatchTarget::SessionUtility,
        // The legacy template fast path covers `new`, `list`, and `reply`.
        Some("new" | "list" | "reply" | "template") => return DispatchTarget::Template,
        _ => {}
    }

    // Flag-driven fast paths, in the legacy precedence order: background
    // sessions are checked before the runner subcommands/flags and before the
    // tmux worktree path.
    if has_flag(argv, "--bg") || has_flag(argv, "--background") {
        return DispatchTarget::Background;
    }
    if first == Some("environment-runner") || has_environment_runner_flag(argv) {
        return DispatchTarget::EnvironmentRunner;
    }
    if first == Some("self-hosted-runner") || has_self_hosted_runner_flag(argv) {
        return DispatchTarget::SelfHostedRunner;
    }
    // `--tmux` is a BOOLEAN commander option (`src/main.tsx:3818`) whose help
    // text merely advertises the `--tmux=classic` spelling. The entrypoint fast
    // path (`src/entrypoints/cli.tsx:249-250`) therefore recognises exactly two
    // literals -- `--tmux`, and `--tmux=classic` -- and only next to a worktree
    // flag. Bare `--tmux=classic` never reaches that path and commander refuses
    // the whole token (`error: unknown option '--tmux=classic'`); `--tmux=<other>`
    // is unknown even WITH a worktree flag. Both must reach the parser, so they
    // are not classified here: answering them here would print
    // `--tmux requires --worktree` for a spelling legacy refuses as a flag.
    let worktree = has_worktree_flag(argv);
    if worktree && (has_tmux_flag(argv) || has_tmux_classic_flag(argv)) {
        return DispatchTarget::Worktree;
    }
    // A bare boolean `--tmux` reaches the action body's `requires --worktree`
    // refusal -- unless a valued spelling is also present, because commander
    // refuses that token during parsing, before any action body runs. Both
    // reads stop at the `--` separator: commander and clap stop parsing
    // options there, so `codeness -p -- --tmux` never sets `options.tmux`
    // (`src/main.tsx:1169-1178` reads the parsed value only) and a
    // `--tmux=<value>` operand behind the separator is never the token the
    // parser refuses. The fast-path arm above is deliberately NOT truncated:
    // `cli.tsx:249-250` scans the whole argv (measured: `--tmux --
    // --worktree`, `--tmux -- --worktree=topic` and `--worktree -- --tmux`
    // all answer the Windows text in legacy).
    let options = before_separator(argv);
    if has_tmux_flag(options) && !has_valued_tmux_flag(options) {
        return DispatchTarget::Worktree;
    }
    // The dash-spelled `--remote` is NOT a service verb. Legacy declares it as
    // an optional-value OPTION (`--remote [description]`,
    // `src/main.tsx:3871`), so `--remote hello -p hi` parses and runs the
    // print session (measured rc 0, no stdout/stderr under the dead-provider
    // stall probe) instead of reaching the remote-control host this arm used
    // to claim for the `-p` refusal. It must therefore reach the parser.
    //
    // `--remote-control`/`--rc` are likewise options, not verbs, and the
    // restored legacy build does not even declare them: its
    // `feature('BRIDGE_MODE')` gate (`src/main.tsx:3873-3876`) is false, so
    // `codeness-legacy --remote-control -p hi` answers
    // `error: unknown option '--remote-control'` rc 1. Leaving them to the
    // parser preserves that; only the bare subcommand spellings below are
    // remote-control verbs.
    if argv.len() == 2 && matches!(argv[1].as_str(), "--update" | "--upgrade") {
        return DispatchTarget::Update;
    }
    DispatchTarget::Main
}

fn has_flag(argv: &[String], flag: &str) -> bool {
    argv.iter()
        .skip(1)
        .any(|arg| arg == flag || (flag.starts_with("--") && arg.starts_with(&format!("{flag}="))))
}

/// The tokens a parser can still read as options: everything before the first
/// `--`. Commander and clap stop option parsing at the separator, so a literal
/// behind it is an operand -- `codeness -p -- --tmux` passes the prompt
/// `--tmux`, it does not set the option.
///
/// Only the action arm uses this view. `cli.tsx:249-250` is an `args.includes`
/// scan that never looks at the separator, so the fast-path arm must keep
/// reading the whole argv: truncating it would send the measured legacy shapes
/// `--tmux -- --worktree`, `--tmux -- --worktree=topic` and
/// `--worktree -- --tmux` to the parser, which runs worktree setup instead of
/// printing the Windows refusal.
fn before_separator(argv: &[String]) -> &[String] {
    let end = argv
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(argv.len());
    &argv[..end]
}

/// The boolean `--tmux` spelling (`src/main.tsx:3818`), matched EXACTLY.
///
/// `--tmux=<value>` is deliberately excluded: see [`has_tmux_classic_flag`].
/// Callers choose the view: the fast-path arm passes the whole argv (legacy's
/// position-blind scan), the action arm passes [`before_separator`].
fn has_tmux_flag(argv: &[String]) -> bool {
    argv.iter().skip(1).any(|argument| argument == "--tmux")
}

/// Legacy's second tmux spelling, `--tmux=classic` (`cli.tsx:249`), matched as
/// the literal it is. It only opens the worktree fast path next to a worktree
/// flag (`:250`); on its own it is commander's unknown option.
fn has_tmux_classic_flag(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .any(|argument| argument == "--tmux=classic")
}

/// Any `--tmux=<value>` spelling. `--tmux` is boolean, so commander only
/// recognises these for options that take a value (`command.js:1802-1808`) and
/// otherwise refuses the token — except for the two literals above squared with
/// a worktree flag, which never reach the parser.
fn has_valued_tmux_flag(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .any(|argument| argument.starts_with("--tmux="))
}

/// Legacy's worktree predicate for the tmux fast path (`cli.tsx:250`):
/// `args.includes('-w') || args.includes('--worktree') ||
/// args.some(a => a.startsWith('--worktree='))`.
///
/// The three spellings are literals on purpose — `-wtopic` is NOT one of them,
/// so `-wtopic --tmux=classic` stays on commander's unknown-option path even
/// though clap reads `-wtopic` as `--worktree topic`. `main.rs::has_worktree_flag`
/// is deliberately wider (it must answer the `Error: --tmux is not supported on
/// Windows` text for `-wtopic --tmux`, which legacy also prints from its action
/// body); only the FAST-PATH decision mirrors the literals.
///
/// The scan is position-blind, like `args.includes`: `--tmux -- --worktree` and
/// `--worktree -- --tmux` are measured legacy Windows refusals (bun 1.4.0,
/// `src/bootstrap-entry.ts`), so a literal behind the separator still counts.
/// `--tmux -- -wfoo` carries no literal and lands on the action arm instead; the
/// two arms share [`DispatchTarget::Worktree`], so which refusal text it prints
/// is `main.rs`'s call.
fn has_worktree_flag(argv: &[String]) -> bool {
    argv.iter().skip(1).any(|argument| {
        argument == "-w" || argument == "--worktree" || argument.starts_with("--worktree=")
    })
}

fn has_environment_runner_flag(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == "--environment-runner")
}

fn has_self_hosted_runner_flag(argv: &[String]) -> bool {
    argv.iter().any(|arg| arg == "--self-hosted-runner")
}

pub fn apply_rewrites(argv: &mut [String]) {
    if argv.len() == 2 && matches!(argv[1].as_str(), "--update" | "--upgrade") {
        argv[1] = "update".into();
    }
    // `src/main.tsx:588-592`, verbatim: legacy restores the `-d2e` alias for
    // `--debug-to-stderr` by rewriting the token before commander parses,
    // "without registering an invalid multi-character short flag in Commander".
    // clap needs the same rewrite for the same reason: `-d` takes an OPTIONAL
    // value, so a raw `-d2e` parses as `-d` with the filter `2e`, which is not
    // what the user typed. This lives here rather than in the flag's own module
    // so there is exactly one pre-parse rewrite hook and no caller can forget
    // to invoke it -- `cli_args` cannot see argv, only the parsed result.
    for argument in argv.iter_mut() {
        if argument == "-d2e" {
            *argument = "--debug-to-stderr".into();
        }
    }
}

/// Environment switches the legacy entrypoint applies before the full CLI
/// loads. `--bare` must flip `CLAUDE_CODE_SIMPLE` during module evaluation
/// rather than inside an action handler, because feature gates read it at
/// import time. Pure so it can be asserted without mutating the process.
pub fn env_overrides(argv: &[String]) -> Vec<(&'static str, &'static str)> {
    let mut overrides = Vec::new();
    // Legacy uses an exact `args.includes('--bare')`, so `--bare=...` is not a
    // bare invocation and must not flip SIMPLE.
    if argv.iter().skip(1).any(|argument| argument == "--bare") {
        overrides.push(("CLAUDE_CODE_SIMPLE", "1"));
    }
    overrides
}

/// Apply [`env_overrides`] to the process environment.
pub fn apply_env_overrides(argv: &[String]) {
    for (name, value) in env_overrides(argv) {
        // SAFETY: the bootstrap path runs before any worker thread (provider,
        // daemon supervisor, background session) is started, so no other thread
        // can observe the environment concurrently.
        unsafe { env::set_var(name, value) };
    }
}

/// Ports of the process-wide accessors in `src/bootstrap/state.ts` that have
/// no host owner.
///
/// The accessors here are the ones the r153 map left as `NONE` and that belong
/// to bootstrap because they are process-lifetime bookkeeping, not session or
/// service state: interaction time (`:40-42`, `:63`), scroll-drain gating
/// (`:64-66`), the post-compaction latch (`:61-62`), the line counters
/// (`:42-44`) and the in-memory error log (`:135`). Cost, duration, model
/// usage and cwd are deliberately absent — `api.rs` `ProviderAccounting`,
/// `tools/workspace.rs` and `main.rs` own those, and this module must not
/// become a second copy of them. Legacy's `STATE` object is a single
/// module-level cell (`state.ts:428`); [`global`] is the same cell.
#[allow(dead_code)]
pub mod state {
    use std::sync::{Mutex, OnceLock};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// `SCROLL_DRAIN_IDLE_MS` (`state.ts:790`).
    pub const SCROLL_DRAIN_IDLE_MS: u64 = 150;
    /// `MAX_IN_MEMORY_ERRORS` (`state.ts:1219`).
    pub const MAX_IN_MEMORY_ERRORS: usize = 100;

    /// One `inMemoryErrorLog` entry (`state.ts:1215-1224`).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct InMemoryError {
        pub error: String,
        pub timestamp: String,
    }

    /// The bootstrap-owned slice of `State` (`state.ts:55-250`).
    #[derive(Debug)]
    pub struct BootstrapState {
        start_time_ms: u64,
        last_interaction_time: u64,
        interaction_time_dirty: bool,
        scroll_drain_deadline_ms: Option<u64>,
        pending_post_compaction: bool,
        total_lines_added: u64,
        total_lines_removed: u64,
        has_unknown_model_cost: bool,
        in_memory_errors: Vec<InMemoryError>,
    }

    impl BootstrapState {
        pub fn new(now_ms: u64) -> Self {
            Self {
                start_time_ms: now_ms,
                last_interaction_time: now_ms,
                interaction_time_dirty: false,
                scroll_drain_deadline_ms: None,
                pending_post_compaction: false,
                total_lines_added: 0,
                total_lines_removed: 0,
                has_unknown_model_cost: false,
                in_memory_errors: Vec::new(),
            }
        }

        /// `state.startTime` (`state.ts:302`).
        pub fn start_time(&self) -> u64 {
            self.start_time_ms
        }

        /// `updateLastInteractionTime()` (`state.ts:667-673`): the default path
        /// only marks the timestamp dirty, so a burst of keypresses collapses
        /// into one clock read. `immediate` is the effect-callback path that
        /// must not wait for a render that may never come.
        pub fn update_last_interaction_time(&mut self, now_ms: u64, immediate: bool) {
            if immediate {
                self.last_interaction_time = now_ms;
                self.interaction_time_dirty = false;
            } else {
                self.interaction_time_dirty = true;
            }
        }

        /// `flushInteractionTime()` (`state.ts:680-690`): called before an Ink
        /// render; only a dirty flag updates the timestamp.
        pub fn flush_interaction_time(&mut self, now_ms: u64) {
            if self.interaction_time_dirty {
                self.last_interaction_time = now_ms;
                self.interaction_time_dirty = false;
            }
        }

        /// `getLastInteractionTime()` (`state.ts:783-785`).
        pub fn last_interaction_time(&self) -> u64 {
            self.last_interaction_time
        }

        /// `markScrollActivity()` (`state.ts:798-807`): every scroll event
        /// restarts the 150 ms drain window.
        pub fn mark_scroll_activity(&mut self, now_ms: u64) {
            self.scroll_drain_deadline_ms = Some(now_ms.saturating_add(SCROLL_DRAIN_IDLE_MS));
        }

        /// `getIsScrollDraining()` (`state.ts:811-813`): true inside the
        /// window, false once it has elapsed.
        pub fn is_scroll_draining(&self, now_ms: u64) -> bool {
            self.scroll_drain_deadline_ms
                .is_some_and(|deadline| now_ms < deadline)
        }

        /// `markPostCompaction()` (`state.ts:771-773`).
        pub fn mark_post_compaction(&mut self) {
            self.pending_post_compaction = true;
        }

        /// `consumePostCompaction()` (`state.ts:777-781`): true once, then
        /// false until the next compaction.
        pub fn consume_post_compaction(&mut self) -> bool {
            std::mem::take(&mut self.pending_post_compaction)
        }

        /// `addToTotalLinesChanged()` (`state.ts:691-694`).
        pub fn add_to_total_lines_changed(&mut self, added: u64, removed: u64) {
            // Diff counts come from tool output, not a trusted small range; a
            // pathological value must not panic a debug build (or wrap in a
            // release one). Saturating keeps the counter monotonic.
            self.total_lines_added = self.total_lines_added.saturating_add(added);
            self.total_lines_removed = self.total_lines_removed.saturating_add(removed);
        }

        /// `getTotalLinesAdded()` / `getTotalLinesRemoved()`
        /// (`state.ts:696-702`).
        pub fn total_lines_added(&self) -> u64 {
            self.total_lines_added
        }

        pub fn total_lines_removed(&self) -> u64 {
            self.total_lines_removed
        }

        /// `setHasUnknownModelCost()` (`state.ts:745-747`). The latch is
        /// one-way, like legacy's.
        pub fn set_has_unknown_model_cost(&mut self) {
            self.has_unknown_model_cost = true;
        }

        /// `hasUnknownModelCost()` (`state.ts:749-751`).
        pub fn has_unknown_model_cost(&self) -> bool {
            self.has_unknown_model_cost
        }

        /// `addToInMemoryErrorLog()` (`state.ts:1215-1224`): a 100-entry FIFO
        /// that drops the oldest entry before pushing.
        pub fn add_to_in_memory_error_log(&mut self, error: InMemoryError) {
            if self.in_memory_errors.len() >= MAX_IN_MEMORY_ERRORS {
                self.in_memory_errors.remove(0);
            }
            self.in_memory_errors.push(error);
        }

        /// `inMemoryErrorLog` (`state.ts:1215`).
        pub fn in_memory_errors(&self) -> &[InMemoryError] {
            &self.in_memory_errors
        }
    }

    /// The process-global `STATE` cell (`state.ts:428`). Legacy initialises
    /// every field once at module load; this does the same on first use.
    pub fn global() -> &'static Mutex<BootstrapState> {
        static GLOBAL: OnceLock<Mutex<BootstrapState>> = OnceLock::new();
        GLOBAL.get_or_init(|| Mutex::new(BootstrapState::new(now_ms())))
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }

    





















































































































     
}
































































































































































































































































































































































































































































































































 
