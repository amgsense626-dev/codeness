#[cfg(not(target_os = "windows"))]
compile_error!("CodeNess is Windows-only; macOS/Linux builds are unsupported.");

// Evaluate formatting expressions once, and journal interactive host notices.
macro_rules! println {
    () => { crate::tty::print_host_line(format_args!(""), false) };
    ($($arg:tt)*) => { crate::tty::print_host_line(format_args!($($arg)*), false) };
}
macro_rules! eprintln {
    () => { crate::tty::print_host_line(format_args!(""), true) };
    ($($arg:tt)*) => { crate::tty::print_host_line(format_args!($($arg)*), true) };
}

mod agent_diagnostics;
mod agent_execution;
mod agent_health;
mod agent_lifecycle;
mod agent_metrics;
mod agent_summary;
mod agents;
mod agents_file;
mod analytics;
mod api;
use codeness::api_errors;
mod attachments;
mod attribution;
mod auth;
mod auto_dream;
mod auto_mode;
mod bootstrap;
mod bootstrap_api;
mod bridge_api;
mod bridge_init;
mod bridge_main;
mod bridge_repl;
mod env_guard;
mod security;
// `bridge_ui` is compiled and deliberately not wired, and this is a measured
// decision (lane r98-ccrclient), not an unfinished one. It is the terminal
// logger for `claude remote-control` (`bridgeUI.ts`), whose only legacy
// consumer is the bridge host `bridgeMain.ts:31` (`import { createBridgeLogger }`).
// That whole entry point is gated off in a build from this tree:
// `src/entrypoints/cli.tsx:112` guards `remote-control|rc|remote|sync|bridge`
// on `feature('BRIDGE_MODE')`, and 87/87 feature literals measure FALSE under
// bun (`.tmp-vim-probe/feature-all-gates-probe.ts`, `BRIDGE_MODE = 'FALSE'`).
// Wiring [`bridge_ui::BridgeUiLogger`] (implementing `crate::bridge_main::BridgeLogger`,
// replacing `StderrBridgeLogger` at `bridge_main.rs:2988`) would therefore make
// this CLI chattier than the spec it ports — the §7 dead-code failure mode
// `docs/rust-rewrite/FEATURE_INVENTORY.md` forbids. What would make it live:
// the bridge fast path running again (`BRIDGE_MODE` true), i.e. registering
// `BridgeUiLogger` as the host logger in the `remote-control` host. Expect
// dead-code warnings; they are the honest signal (see `swarm` above).
mod bridge_ui;
// `ccr_client` is compiled and deliberately not wired, and this is a measured
// decision (lane r98-ccrclient), not an unfinished one. It is the CCR v2 worker
// client (`ccrClient.ts`). Nothing in this crate constructs `CcrClient::new`
// outside its own tests — `grep -n "ccr_client::" rust/` has no production hit
// and the reachability probe reports 0 in-edge sources — so it is a pure seam.
// Legacy reaches a concrete `CCRClient` on exactly two paths, both unavailable
// here: (a) `src/cli/remoteIO.ts:120` under
// `CLAUDE_CODE_USE_CCR_V2`, reached from `print.ts:5231`'s
// `new RemoteIO(...)` when `--sdk-url` is given. `--sdk-url` is now declared
// and its WebSocket path is live (`run_sdk_remote`); the CCR v2 selection is
// explicitly refused by `print_io::WebSocketRemoteTransportFactory` instead of
// being silently downgraded. (b) the remote-control bridge
// (`replBridgeTransport.ts` → the repl bridge), gated off by
// `src/entrypoints/cli.tsx:112` on `feature('BRIDGE_MODE')` (measured FALSE,
// see `bridge_ui` above). Expect dead-code warnings; they are the honest
// signal for this adapter, not for the WebSocket path.
mod ccr_client;
mod chrome;
mod cli_args;
mod collapse_read_search;
mod command_history;
mod command_queue;
mod command_registry;
mod commands;
mod commit_attribution;
mod compact;
mod config_transaction;
mod computer_use;
mod concurrency_utils;
mod config;
mod context;
mod context_analysis;
mod context_breakdown;
mod custom_api_storage;
mod deep_link;
mod deployment_limits;
mod diagnostics;
mod direct_connect;
mod embedded_search;
mod error_log;
mod extract_memories;
mod file_history;
mod files_api;
mod format;
mod fs_atomic;
mod fs_operations;
// The pure parsers behind `src/utils/gitDiff.ts` (`parseShortstat`,
// `parseGitNumstat`, `parseGitDiff` and the single-file `ToolUseDiff` builders).
// Compiled and deliberately not wired: their only legacy consumers are the
// unported `/diff` React hook (`useDiffData.ts`) and the FileEdit/FileWrite
// tools. The async fetchers themselves stay unported; see the module header.
mod git_diff;
mod git_operation;
// The branch/remote/state half of `src/utils/git.ts` — filesystem readers for
// HEAD/refs/config/worktrees plus the `git` subprocess helpers, ported in
// `git_state.rs`. `context::git_snapshot` is the production consumer.
mod git_state;
mod github_oauth;
mod headless_policy;
mod hooks;
mod i18n;
mod ide;
mod image_paste;
mod image_resizer;
mod install_github_app;
mod instruction_context;
mod json;
mod logging;
// PARKED (B5, undecided contract), per lane r98-smallmods. The legacy
// read-through is already live via `config.rs::codeness_config`; the unwired half is
// reversible provider import/export. Legacy's only provider surface is
// `/provider [info|use|add|rename|remove]` (`src/commands/provider/provider.ts:128`)
// — it has no import subcommand — so there is no legacy behaviour to port yet.
// Recovery: a `--import-legacy-providers` surface calling
// `legacy_config::{import,export}_legacy_providers`.
mod legacy_config;
mod lifecycle;
mod list_sessions;
mod lsp_diagnostics;
mod markdown_config;
mod mcp;
mod mcp_claudeai;
mod mcp_registry;
mod memory_file_detection;
mod messages;
mod model_catalog;
mod model_runtime;
mod model_tiers;
mod native_installer;
mod output;
mod output_styles;
mod permission_mode;
mod plan_mode_state;
mod permission_prompt;
mod permission_rules;
mod permission_updates;
mod permissions;
// Performance monitoring system: metrics collection, storage, dashboard, alerting, diagnostics
mod perf;
// The plan-file store (`src/utils/plans.ts`): plans directory resolution,
// path/format, resume restore and fork copy. `PlanModeState` keeps the live
// mode; this module owns where its file lives and how a resumed/forked
// session finds it.
mod plans;
// The text-mode `/plan` caller: request classification, the "Current Plan"
// rendering and the external-editor seam (`src/commands/plan/plan.tsx`).
mod plan_file;
// The two §3 service ports round 85's services lane landed: policy limits
// (`src/services/policyLimits/`) and remote managed settings
// (`src/services/remoteManagedSettings/`). See the module headers for the
// exact disclosure of what is ported and what stays caller-side.
/// The `codeness plugin` verb grammar (help bytes, dispatch, usage errors) —
/// salvaged from dead lane r53-plugin's final artifact and wrapped here as one
/// module instead of a `#[path]` mount, because that file's own wrapper line
/// (`mod plugin_verb { ... }`) would otherwise nest it one level deeper than
/// its callers spell it. Contents byte-preserved; only the wrapper moved. See
/// `commands::plugin_command` for the seam and
/// `.loop/r53-lanes/plugin-verb-probes.txt` for the measured contract.
mod plugin_grammar;
mod plugins;
mod policy_limits;
mod print_io;
mod prompt_environment;
mod prompt_memory;
mod prompt_shell;
mod prompt_suggestion;
mod provider_types;
mod proxy_bypass;
// The reachable half of `src/utils/queryHelpers.ts` — the terminal-turn
// success predicate shared by the query loop and the output gate.
mod query_helpers;
// (`src/utils/QueryGuard.ts` was deleted with its module: zero production
// callers — the TUI keeps its own synchronous busy flag, and a second,
// unwired busy marker only invited divergence.)
// Controlled same-process ConPTY lifecycle (Windows only). Compiles and
// type-checks its FFI; the acceptance harness that drives a real child through
// it is `tests/tui_pty_acceptance.rs`.
mod pty;
mod qr;
// The three remote/transport ports below (`remote_session` = `src/remote/`,
// `remote_transport` = `src/cli/transports/`, `remote_settings_sync` =
// `src/services/remoteManagedSettings/`) are compiled and deliberately NOT
// called — a measured decision, not an unfinished one, in the same shape as
// `telemetry` further down.
//
// `remote_session` + `remote_transport` serve the bridge / RemoteIO path, which
// legacy gates off in a build from this tree, so wiring them would build code
// the shipped spec cannot reach:
//   * `src/entrypoints/cli.tsx:112` guards the whole
//     `remote-control|rc|remote|sync|bridge` entry point on
//     `feature('BRIDGE_MODE')`, and `.tmp-vim-probe/feature-all-gates-probe.ts`
//     measures that flag FALSE (87/87 gates falsy);
//   * the transports' other production constructor is `RemoteIO`
//     (`src/cli/remoteIO.ts:88`), built under `--sdk-url`
//     (`src/cli/print.ts:5231`). That path is live in round 143:
//     `main.rs::run_sdk_remote` builds `RemoteIo` through
//     `print_io::WebSocketRemoteTransportFactory`, so the WebSocket adapter is
//     reached from the binary. The SSE/Hybrid selections remain explicitly
//     refused there;
//   * `rust/bridge_repl.rs` (the Rust port of the bridge consumer) re-implements
//     its own SSE/WebSocket transport internally, so nothing here calls this
//     module;
// What would make the remaining transports live: declare `BRIDGE_MODE` (or
// wire the CCR v2 / POST-ingress selections that
// `print_io::WebSocketRemoteTransportFactory` refuses), and add the
// `CcrClient` adapter over `rust/ccr_client.rs`. Expect dead-code warnings;
// as with `telemetry`, they are the honest signal.
//
// `remote_settings_sync` is a *different* case: its READ path is live. Legacy
// (`src/utils/managedEnv.ts:159`, `src/utils/settings/settings.ts:324,383,682`)
// consults an eligible-gated sync read of `<config-home>/remote-settings.json`,
// so a stale or hand-seeded file becomes `policySettings`. `rust/config.rs` now
// performs that read through `remote_settings_sync::policy_settings_from_cache`
// at the same eligibility point, and `/logout` deletes the file. The two init
// entry points that would FETCH and write it are bare `return`s in this tree
// (`index.ts:514-516`, `:523-525`) and the poll has no caller, so no fetcher is
// wired: `fetch_and_load` and `fetch_once` remain reference-only.
mod remote_session;
mod remote_settings_sync;
mod remote_transport;
mod retry;
mod runtime;
// `rg` resolution — legacy's `src/utils/ripgrep.ts`, including the vendored
// binary the tree already ships. Kept as its own module so `/doctor`, the
// sandbox dependency probe and the Grep/Glob executors all read ONE answer.
mod ripgrep;
mod sandbox;
mod session;
mod session_jsonl;
mod session_log;
mod session_memory;
mod session_runner;
mod settings_sync;
mod skill_source;
mod skills;
mod slash;
mod startup_dispatch;
mod startup_environment;
mod startup_settings;
mod stats_aggregate;
mod streaming_tool_executor;
mod structured_io;
mod system_prompt;
// Registered so the real crate type-checks it — swarm was previously only ever
// compiled inside a scratch crate with stubs, which is the same evidence shape
// that hid cron's 5 type errors and lsp's normalize_path bug. Compiling is NOT
// the same as migrated: nothing in main.rs or tools/ calls into `swarm`, the
// teammate turn loop is unported (see runner.rs header), and the 5-step plan in
// docs/rust-rewrite/SWARM_WAVE4_VERDICT.md still gates wiring on making
// state.rs writes key-preserving first. Expect dead-code warnings; they are the
// honest signal that this module is compiled and unreachable.
mod swarm;
mod team_memory_sync;
mod team_secret_scanner;
// Telemetry is compiled and deliberately NOT called at startup, and this is a
// measured decision (lane r55b-tel, base 732b68c), not an unfinished one. The
// spec emits nothing here: running `.tmp-vim-probe/telemetry-inert-oracle.ts`
// under bun against this tree's `src/` gave a spy analytics sink 0 events,
// `isTelemetryEnabled()` false, `initializeTelemetry()` -> undefined,
// `logOTelEvent()` -> undefined, and Perfetto still disabled even with
// CLAUDE_CODE_PERFETTO_TRACE=1 set by hand, because `feature('PERFETTO_TRACING')`
// measures falsy. So a Rust emitter would make this CLI chattier than the
// spec it is porting, which docs/rust-rewrite/FEATURE_INVENTORY.md §7 forbids
// ("parked by decision ... that is *consistent* with the gate, do not 'fix'").
// Wiring `telemetry::install()` here would additionally be theatre rather than
// reachability: its `Installation` has no consumer (no reference to it exists
// outside telemetry.rs), there is no atexit/cleanup registry in this crate for
// `flush_on_exit` to hook, and legacy's own init has no observable effect to
// mirror — `initializeTelemetry` returns before constructing a meter, so
// `setMeter` and the whole attributed-counter path never run. The module's
// inertness is pinned against the SPEC, not just against itself, by
// `telemetry::tests::legacy_fork_state_is_pinned`, which re-reads all five
// severs from `src/utils/telemetry/` on every `cargo test`; restoring any one
// of them in the TypeScript reddens that test rather than silently making this
// reachable. Expect dead-code warnings here; like `swarm` above, they are the
// honest signal.
mod telemetry;
mod teleport;
mod theme_commands;
mod theme_ui;
mod themes;
mod timestamps;
mod tips;
mod token_budget;
mod tokens;
mod tool_discovery;
mod tool_loop;
mod tool_pairing;
mod tool_use_summary;
mod tools;
mod transport_deadline;
mod trusted_device;
mod tty;
// `codeness update` — the real self-update path (`src/cli/update.ts`,
// `src/main.tsx:4368`). Reached from `commands.rs::service_notice`'s `"update"`
// arm through [`update_command::update_command`].
mod update_command;
mod upstream_proxy;
mod validation;
mod voice;
mod web_setup;
mod worktree_git;
mod words;
mod workspaces;

// Shared test-support: the writable, non-repository, run-stable scratch root
// (`rust/test_support.rs`) that the bin's unit tests and the `tests/`
// integration targets both reach. Test-only, so it never links into the CLI.
#[cfg(test)]
mod test_support;

use std::{
    collections::HashSet,
    io::{self, IsTerminal},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};

use api::{
    ApiClient, MAX_OUTPUT_TOKENS_RECOVERY_LIMIT, Message, RichMessage, RichOptions, TurnStatus,
};
use bootstrap::{DispatchTarget, apply_rewrites, classify};
use cli_args::{InputFormat, Options, OutputFormat, PermissionMode};
use command_queue::{PromptInputMode, QueueAuditSink, QueuePriority, TurnQueue};
use commands::dispatch_command;
use config::Settings;
use hooks::{HookEvent, HookOutcome, Hooks};
use output::{OutputMetadata, OutputTransaction, OutputWriter, StructuredMessage};
use permissions::{Decision, PermissionContext, Permissions};
use provider_types::ApiFormat;
use session::{Session, SessionLocator};
use tools::{LocalTools, ToolCall, ToolDefinition, ToolResult};

/// chalk.red's measured byte shape for a refusal written to stderr: the span
/// closes with `39` before each newline, and the trailing newline of
/// `chalk.red('…\n')` leaves one more empty span (`tests/cli_color_fixture.rs`
/// records the measurement). Level 0 prints the plain line.
fn refusal_line(line: &str, red: bool) -> String {
    if red && crate::tty::colour::level() > 0 {
        format!("\x1b[31m{line}\x1b[39m\n\x1b[31m\x1b[39m")
    } else {
        format!("{line}\n")
    }
}

/// The one translation of the deprecated `--thinking enabled` flag into an
/// effort value. It applies only when no `--effort` was given; the wire value
/// still comes from `ModelRuntime::request_effort`, which layers
/// `CLAUDE_CODE_EFFORT_LEVEL` over the session preference. Seeding
/// `options.effort` with this before the runtime is built keeps the later
/// `registry.effort = models.request_effort()` refresh from overwriting it
/// with a different answer.
fn thinking_implied_effort(options: &Options) -> Option<&'static str> {
    (options.effort.is_none() && options.thinking.as_deref() == Some("enabled")).then_some("high")
}

fn busy_effort_mirror(
    client: &ApiClient,
    registry: &ToolRegistry,
) -> tty::pending_effort::EffortMirror {
    tty::pending_effort::EffortMirror::capture(
        tty::pending_effort::RequestEffort {
            level: registry.effort.clone(),
            thinking: registry.thinking_mode.clone(),
            budget: registry.thinking_budget_tokens,
        },
        |options| client.effort_report(options),
    )
}

fn refresh_busy_effort(client: &ApiClient, registry: &ToolRegistry) {
    if let Some(live) = &registry.live_controls {
        live.effort.refresh(busy_effort_mirror(client, registry));
        live.effort
            .record_usage(registry.last_usage.as_ref(), registry.prompt_usage);
    }
}

fn sync_busy_effort(
    options: &mut Options,
    models: &mut model_runtime::ModelRuntime,
    client: &ApiClient,
    registry: &mut ToolRegistry,
) -> Result<()> {
    let Some(live) = registry.live_controls.clone() else {
        return Ok(());
    };
    let before = registry.effort.clone();
    let mode = live.effort.commit(|level| -> Result<()> {
        models.set_effort_level(options, level)?;
        registry.effort = models.request_effort();
        registry.rich |= level.is_some();
        Ok(())
    })?;
    if let Some(mode) = mode {
        registry.thinking_mode = Some(mode);
    }
    if registry.effort != before {
        // An explicit `/effort` level change (queued while a turn was busy)
        // revokes a remembered gateway rejection so the next request asks for
        // the level again. A bare thinking toggle does not, because the level
        // is unchanged.
        client.clear_effort_rejections();
    }
    refresh_busy_effort(client, registry);
    Ok(())
}

fn main() {
    // Bun dispatches embedded search tools before application startup; the
    // shell-snapshot find/grep wrappers invoke this binary as bfs/ugrep, so the
    // same names must be answered before clap sees their arguments.
    if let Some(code) = embedded_search::run_as_embedded_tool() {
        std::process::exit(code);
    }
    diagnostics::install_panic_hook();
    // Attach the default file sink as early as possible so the events queued
    // before this point are replayed into it. A missing config dir or unwritable
    // log is non-fatal: the in-memory ring and the bounded queue keep working.
    if let Ok(config_dir) = auth::config_dir() {
        error_log::attach_default_file_sink(config_dir.join("error.log"));
    }
    let result = run();
    // `disposeDebugLogging` (`debug.ts:190-194`): flush the buffered writer on
    // every normal return. Fast paths that call `process::exit` still bypass
    // this, which is legacy's own gap.
    let _ = diagnostics::dispose_debug_logging();
    if let Err(error) = result {
        error_log::log_error(&format!("{error:#}"));
        // Legacy validation failures print `Error: {text}` and exit 1 at the
        // validation site (`src/main.tsx:1824-1865`); clap parser diagnostics
        // print bare, starting at `error:` (see the clap arm below), while
        // every other runtime error keeps the CLI's `codeness:` prefix.
        if let Some(tmux) = error.downcast_ref::<validation::TmuxRefusal>() {
            // `src/main.tsx:1176-1186` writes `chalk.red('Error: …\n')`: the
            // SGR opens before `Error` and closes after the newline. `main`
            // owns the decision because `validation.rs` must stay terminal-free.
            eprint!("{}", refusal_line(&format!("Error: {tmux}"), true));
        } else if let Some(validation_error) = error.downcast_ref::<validation::ValidationError>() {
            eprint!(
                "{}",
                refusal_line(
                    &format!("Error: {validation_error}"),
                    validation_error.is_red()
                )
            );
        } else if let Some(chrome) = error.downcast_ref::<ChromeSetupFailure>() {
            // `main.tsx:1565` prints this exact line before `exit(1)`.
            eprintln!("Error: {chrome}");
        } else if let Some(invalid) = error.downcast_ref::<mcp::McpConfigInvalidError>() {
            // `main.tsx:1468-1475` writes `Error: Invalid MCP configuration:\n`
            // then one `path: message` line per issue. `McpConfigInvalidError`'s
            // Display already carries that body, so the handler must NOT add the
            // `codeness:` prefix that the generic arm uses.
            eprintln!("Error: {invalid}");
        } else if let Some(clap_error) = error.downcast_ref::<clap::Error>() {
            // clap's Display IS the rendered diagnostic (message, usage and
            // `For more information` tail). The generic arm's `{error:#}` walks
            // anyhow's chain and appends the value parser's own error a second
            // time (`…: unsupported permission mode bogus`), which no legacy
            // refusal does. One rendering, one line block, and no program
            // prefix: commander's parser refusals start at `error:` itself
            // (`commander/lib/command.js:2095`), so only the runtime arm below
            // carries `codeness:`. Legacy's rc 1 is kept below rather than
            // clap's default 2.
            eprint!("{clap_error}");
        } else if error.downcast_ref::<HeadlessUnauthenticated>().is_some()
            || error
                .downcast_ref::<commands::HeadlessApiErrorEmitted>()
                .is_some()
        {
            // The synthetic assistant + result frames are already on stdout;
            // legacy's headless refusal writes nothing to stderr. rc 1 comes
            // from the shared exit below.
        } else {
            // A provider transport failure is rendered through legacy's
            // `formatAPIError` before it reaches stderr; every other run error
            // keeps the anyhow chain as before.
            eprintln!("codeness: {}", render_run_error(&error));
        }
        std::process::exit(lifecycle::requested_reason().map_or(1, |reason| reason.exit_code()));
    }
    if let Some(reason) = lifecycle::requested_reason() {
        std::process::exit(reason.exit_code());
    }
}

/// The persisted global-config `verbose` flag, legacy's
/// `getGlobalConfig().verbose` (`src/main.tsx:1133`). Read through the same
/// seam `persisted_trust_for_cwd` uses: `load_global_config` over
/// `default_global_config()`, so a missing or unreadable file answers `false`
/// (the default) instead of failing startup.
fn global_config_verbose() -> bool {
    let Ok(paths) = config::SettingsPaths::resolve() else {
        return false;
    };
    global_config_verbose_in(&paths.codeness_home)
}

/// [`global_config_verbose`] with the config home supplied, so the read is
/// testable against a fixture directory instead of the developer's real
/// `~/.codeness/config.json`.
fn global_config_verbose_in(codeness_home: &std::path::Path) -> bool {
    let file = codeness_home.join("config.json");
    let backup = codeness_home.join("backups");
    let global =
        config::load_global_config(&file, &config::default_global_config(), &backup, 0).config;
    global
        .get("verbose")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// `lockCurrentVersion` (`installer.ts:1048`), started once per session by
/// `setup()`'s `void lockCurrentVersion()` (`src/setup.ts:303`): claim the
/// running version so another process's update or retention sweep cannot
/// delete this binary mid-session.
///
/// Legacy holds the lock for the whole process and unlinks it from
/// `process.on('exit')`/`SIGINT`/`SIGTERM`. Rust has no ambient exit hook, so
/// the guard is owned by a value held in `run()` and released from [`Drop`],
/// which runs on `run()`'s normal return and on every `?` early return — the
/// same lifetime mechanism [`native_installer::ProcessLifetimeLocks`]
/// documents for its own registry. `main()`'s later `std::process::exit` calls
/// all run after `run()` has returned, so they see the lock already released.
struct RunningVersionLock {
    guard: Option<native_installer::PidLockGuard>,
}

/// Legacy's concurrent-session PID record (`concurrentSessions.ts:59-109`).
/// This is process-liveness metadata, not the JSONL transcript disabled by
/// `--no-session-persistence`; legacy still writes it on that shape.
struct ConcurrentSessionRegistration {
    path: std::path::PathBuf,
}

impl ConcurrentSessionRegistration {
    fn register(config_home: &std::path::Path, session_id: &str) -> Option<Self> {
        let cwd = std::env::current_dir().ok()?;
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
        Self::register_at(
            config_home,
            std::process::id(),
            session_id,
            &cwd,
            started_at,
            entrypoint.as_deref().unwrap_or("sdk-cli"),
        )
    }

    fn register_at(
        config_home: &std::path::Path,
        pid: u32,
        session_id: &str,
        cwd: &std::path::Path,
        started_at: u64,
        entrypoint: &str,
    ) -> Option<Self> {
        let directory = config_home.join("sessions");
        let path = directory.join(format!("{pid}.json"));
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            std::fs::create_dir_all(&directory)?;
            let record = serde_json::json!({
                "pid": pid,
                "sessionId": session_id,
                "cwd": cwd,
                "startedAt": started_at,
                "kind": "interactive",
                "entrypoint": entrypoint,
            });
            Ok(std::fs::write(&path, serde_json::to_string(&record)?)?)
        })();
        if let Err(error) = result {
            log_debug(&format!("[concurrentSessions] register failed: {error}"));
            return None;
        }
        Some(Self { path })
    }
}

impl Drop for ConcurrentSessionRegistration {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log_debug(&format!("[concurrentSessions] cleanup failed: {error}"));
        }
    }
}

/// Non-TTY stdout already makes this a headless session in both CLIs
/// (`main.tsx:806-809`). In that one shape, no-session-persistence also keeps
/// legacy's PID registration alive before its print-input check; Rust must not
/// replace that observable startup with its interactive-stdin refusal.
fn headless_no_persistence_allows_piped_stdin(
    no_session_persistence: bool,
    stdout_is_terminal: bool,
) -> bool {
    no_session_persistence && !stdout_is_terminal
}



































































impl RunningVersionLock {
    /// The production acquisition over the live executable. A failure to name
    /// the executable is a debug line, not a startup refusal: the lock protects
    /// an update from deleting the running image, and legacy's own call is
    /// `void`-ed (`setup.ts:303`).
    fn acquire() -> Self {
        let Ok(executable) = std::env::current_exe() else {
            log_debug("version lock: could not resolve the running executable");
            return Self { guard: None };
        };
        let dirs = update_command::install_directories(&executable);
        Self::acquire_in(dirs.as_ref(), &executable)
    }

    /// The acquisition over an explicit install layout, so tests can drive a
    /// scratch tree instead of the developer's home.
    ///
    /// Both `None`-shaped outcomes are deliberate no-ops that write no lock
    /// file and create no directory:
    /// * no home directory, so [`update_command::install_directories`] cannot
    ///   name the installer trees;
    /// * the executable is not inside `<config data>/claude/versions`, the
    ///   containment test legacy makes with `execPath.includes(dirs.versions)`
    ///   (`installer.ts:1052`) and
    ///   [`native_installer::lock_current_version`] makes before touching the
    ///   lock directory. That is this port's ordinary layout and therefore a
    ///   documented no-op, not a missing step: `cargo run` starts from
    ///   `target/`, `codeness install` copies to `~/.local/bin/codeness.exe`
    ///   (`commands.rs:8479-8491`, no versions tree), and `codeness update`
    ///   replaces the installed image in place (`update_command.rs:34-37`).
    ///   Nothing would ever run from a versions directory here, so inventing
    ///   one would only hand the retention sweep a version this build never
    ///   installed. A lock file is written only on the containment match.
    fn acquire_in(
        dirs: Option<&native_installer::BaseDirectories>,
        executable: &std::path::Path,
    ) -> Self {
        let Some(dirs) = dirs else {
            log_debug("version lock: no installer directories resolved");
            return Self { guard: None };
        };
        let probe = native_installer::SystemProcessProbe;
        let log = |message: &str| log_debug(message);
        let env = native_installer::LockEnv {
            probe: &probe,
            current_pid: std::process::id() as i64,
            current_exec_path: executable.display().to_string(),
            now_ms: auto_dream::now_ms(),
            // `installer.ts:1088` logs the acquisition through
            // `logForDebugging`; a failed acquisition is non-fatal there, so
            // both channels stay on the debug log rather than stderr.
            log: &log,
            log_error: &log,
        };
        let guard = native_installer::lock_current_version(dirs, executable, &env);
        if guard.is_some() {
            log_debug(&format!(
                "Acquired PID lock on running version: {}",
                executable.display()
            ));
        }
        Self { guard }
    }

    /// `release` re-checks PID ownership (`pidLock.ts:277-287`), so a lock
    /// another process has since taken is left alone; no failure escapes.
    fn release(&self) {
        if let Some(guard) = self.guard.as_ref() {
            guard.release(&|message: &str| log_debug(message));
        }
    }
}

impl Drop for RunningVersionLock {
    fn drop(&mut self) {
        self.release();
    }
}
















































































/// Startup IDE auto-discovery: the `initializeIdeIntegration` →
/// `findAvailableIDE` → `addIde` chain that writes `dynamicMcpConfig.ide`
/// (`src/utils/ide.ts:1288-1297`, `src/hooks/useIDEIntegration.tsx:24-73`,
/// `useIDEIntegration.tsx:43-50`).
///
/// Runs the production detection path ([`ide::find_available_ide_once`],
/// which is `cleanupStaleIdeLockfiles` + one `detectIDEs(false)` with the
/// `ides.length === 1` rule) when the auto-connect gate
/// ([`ide::should_auto_connect_ide_from_env`]) is open, and returns the
/// single [`mcp::McpServerEntry`] named `ide` for
/// [`mcp::connect_startup_servers_with_ide`]. Returns an empty `Vec` when
/// the gate is closed or detection finds zero or more than one IDE (the
/// user must use `/ide` to choose, per `findAvailableIDE`'s contract).
///
/// Two things the gate answers differently from legacy, both fail-closed
/// (documented on [`ide::should_auto_connect_ide_from_env`]):
/// - `auto_connect_ide_setting` (the persisted global config key) is
///   `false`: Rust has no `getGlobalConfig().autoConnectIde` reader, so the
///   `--ide` flag, `CLAUDE_CODE_AUTO_CONNECT_IDE`, `isSupportedTerminal()`
///   and `CLAUDE_CODE_SSE_PORT` carry the gate. The persisted key defaults
///   to `false` in legacy too (`DEFAULT_GLOBAL_CONFIG.autoConnectIde = false`,
///   `config.rs:5811`), so the gap is only for users who explicitly set it.
/// - `ideToInstallExtension` is `None`: it is only ever set by `/ide`'s
///   `onInstallIDEExtension` (`ide.tsx:479`), which has no Rust consumer.
fn ide_startup_entry(auto_connect_ide_flag: bool) -> Vec<mcp::McpServerEntry> {
    // Gate first: with the auto-connect gate closed the detection closure --
    // and the TCP probes and MCP connection it performs -- is never reached.
    // [`ide::open_ide_session_from_env`] is the shared gate/connect split, so a
    // test can prove the disabled branch opens no socket.
    ide::open_ide_session_from_env(auto_connect_ide_flag, ide::find_available_ide_once)
        .map(|detected| vec![ide::ide_entry_from_detected(&detected)])
        .unwrap_or_default()
}

/// Arm the process debug log from the parsed flags. Routing, filtering and the
/// buffered writer live in [`crate::diagnostics`] (legacy `src/utils/debug.ts`);
/// this is the one production arm point.
fn init_debug_logging(_options: &Options) {
    crate::diagnostics::arm_debug_logging_from_process(&api::new_uuid());
}

/// One debug line. A no-op when debug logging is off: the `logForDebugging`
/// gate lives in [`crate::diagnostics::log_for_debugging`], so call sites need
/// no check of their own.
pub(crate) fn log_debug(message: &str) {
    crate::diagnostics::log_for_debugging(message, crate::diagnostics::DebugLogLevel::Debug);
}

/// The persisted fast-mode intent, legacy `getInitialFastModeSetting`
/// (`src/utils/fastMode.ts:149-165`): `isFastModeEnabled()`
/// (`!isEnvTruthy(CLAUDE_CODE_DISABLE_FAST_MODE)`, `fastMode.ts:38-40`)
/// plus a merged-chain read of `fastMode` with the
/// `fastModePerSessionOptIn` leg. Installed on the main client via
/// `ApiClient::with_fast_mode` and on every child `client_factory` client
/// for the same rule (see `install_child_runner`).
///
/// `read_user_setting` walks the user source only (`config.rs:2873-2890`);
/// legacy's `getInitialSettings()` (`fastMode.ts:159-164`) is the FULLY
/// merged chain (every source wins in order). A `fastMode` set only in
/// project/local/flag settings would be missed here -- recorded, not
/// silent: the user source covers the home `/fast` writes to
/// (`userSettings`, `commands.rs:12415`), the canonical persisted value.
/// `true` requires the raw JSON to be exactly `true`
/// (legacy `settings.fastMode === true`, `fastMode.ts:164`); anything
/// else is legacy's `false` shape. The org-entitlement / statsig leg
/// (`isFastModeAvailable()`, `fastMode.ts:42-47`) is NOT recomputed here:
/// `api.rs` represents it as `ProviderKind::Anthropic` plus the wire-level
/// "Fast mode is not enabled" rejection fallback (see `retry.rs`). The
/// model leg (`isFastModeSupportedByModel`, `fastMode.ts:167-176`) and the
/// cooldown leg (`isFastModeCooldown`, `fastMode.ts:315-317`) are evaluated
/// per request inside `api.rs`.
fn persisted_fast_mode_intent() -> bool {
    let enabled = !std::env::var("CLAUDE_CODE_DISABLE_FAST_MODE")
        .ok()
        .is_some_and(|value| config::is_env_truthy(&value));
    let paths = config::SettingsPaths::resolve_with_settings(None).ok();
    let get_bool = |paths: &Option<config::SettingsPaths>, key: &str| {
        paths
            .as_ref()
            .and_then(|paths| paths.read_user_setting(key))
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    };
    enabled && get_bool(&paths, "fastMode") && !get_bool(&paths, "fastModePerSessionOptIn")
}

/// A refusal legacy's mcp grammar emits before any settings or session work,
/// and which clap's parse cannot reach.
enum McpLegacyRefusal {
    /// `error: unknown command '<name>'` on stderr at rc 1. After a literal
    /// `--`, commander keeps every token as an OPERAND, so a dash-headed one
    /// is an unknown command, not an unknown option (measured: `mcp -- --help`
    /// → rc 1 + `error: unknown command '--help'` + a `--lp` suggestion;
    /// `mcp -- -h`, `mcp -- --bogus`, `mcp -- --version` likewise).
    UnknownCommand(String),
    /// A verb's operand list has the wrong arity. After a parent-level `--`,
    /// commander hands a known verb its whole tail as OPERANDS, so a help flag
    /// there is a positional: `mcp -- serve --help` reports
    /// `error: too many arguments for 'serve'. Expected 0 arguments but got 1.`
    /// (71 B, rc 1) and `mcp -- add --help` fills `name` with `--help` and
    /// reports `error: missing required argument 'commandOrUrl'` (48 B, rc 1).
    /// Neither reaches clap's help path, which is why this cannot live in the
    /// grammar.
    Parse(mcp::McpParseError),
    /// The mcp parent page on STDOUT at rc 0: `mcp help ""` reaches
    /// `_dispatchHelpCommand` with a falsy target, which calls `this.help()`
    /// (`commander@13.1.0/lib/command.js:1362-1365`).
    ParentHelpStdout,
    /// The mcp parent page on STDERR at rc 1: `mcp help <unknown>` falls
    /// through `_dispatchHelpCommand` to `_dispatchSubcommand`, finds no
    /// command and calls `this.help({ error: true })` (`command.js:1362-1376`,
    /// `:1337-1338`). Measured for `mcp help --help`, `mcp help bogus` and even
    /// `mcp help help`: 1,790 B stderr, empty stdout, rc 1.
    ParentHelpStderr,
}

/// Reproduce the mcp refusals that clap's parse discards (see
/// [`McpLegacyRefusal`]). Returns `None` for every shape the normal mcp
/// dispatch already handles, including known verbs and `mcp help <verb>`.
fn mcp_legacy_refusal(
    argv: &[String],
    command: Option<&cli_args::Command>,
) -> Option<McpLegacyRefusal> {
    let cli_args::Command::Mcp(args) = command? else {
        return None;
    };
    // A `--` at the mcp PARENT level: the token immediately after `mcp`. clap
    // strips that separator, so `mcp -- --help` reaches the mcp grammar as
    // `["--help"]`, and its help-anywhere rule answers with the parent page at
    // rc 0. Only the parent-level position counts: a `--` after a verb belongs
    // to that verb (`mcp add <config> <name> -- python script.py` separates a
    // stdio command line, and treating `python` as a parent operand turned a
    // working add into `error: unknown command 'python'`).
    if let Some(mcp_at) = argv.iter().position(|token| token == "mcp") {
        if argv.get(mcp_at + 1).map(String::as_str) == Some("--") {
            let operands: Vec<String> = argv[mcp_at + 2..].to_vec();
            if let Some(first) = operands.first() {
                // `help` and known verbs are ordinary commander dispatch after
                // `--`; only an unrecognised operand is refused here.
                if first != "help" && mcp::McpVerbSpec::find(first).is_none() {
                    return Some(McpLegacyRefusal::UnknownCommand(first.clone()));
                }
                // A KNOWN verb receives the rest as operands, never as options,
                // so a `--help` or `-d` there is an argument-count question.
                if let Some(error) = mcp::parent_operand_refusal(&operands) {
                    return Some(McpLegacyRefusal::Parse(error));
                }
            }
        }
    }
    if args.args.first().map(String::as_str) == Some("help") {
        match args.args.get(1) {
            Some(target) if target.is_empty() => {
                return Some(McpLegacyRefusal::ParentHelpStdout);
            }
            Some(target) if mcp::McpVerbSpec::find(target).is_none() => {
                return Some(McpLegacyRefusal::ParentHelpStderr);
            }
            _ => {}
        }
    }
    None
}

/// The startup Chrome hook (`src/main.tsx:1531-1583`). Legacy reads the
/// explicit flag, stores it for teammates (`setChromeFlagOverride`), evaluates
/// `shouldEnableClaudeInChrome` + the claude.ai subscriber check, and only when
/// that fails evaluates `shouldAutoEnableClaudeInChrome`. A held gate runs
/// `setupClaudeInChrome` and merges its MCP entry, allowed tools and system
/// prompt into the session.
///
/// Placement: after permission-mode resolution and BEFORE the trust dialog /
/// `ToolRegistry::open`. Legacy's block sits after `--mcp-config` parsing and
/// before its enterprise-MCP check; in this CLI `--mcp-config` is parsed inside
/// `ToolRegistry::discover`, so the entry is threaded there and the enterprise
/// refusal is applied at the same relative point (after the merge).
///
/// Everything the decision reads is legacy `getGlobalConfig()` state:
/// `claudeInChromeDefaultEnabled`, `cachedChromeExtensionInstalled`, and
/// `cachedGrowthBookFeatures.tengu_chrome_auto_enable`. A positive extension
/// scan is persisted back to the same legacy document, matching
/// `setup.ts:364-378`.
fn resolve_chrome_startup(
    options: &mut Options,
    session_bypass_permissions: bool,
) -> Result<Option<ChromeStartup>> {
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let global_file = paths.legacy_global_config_file();
    let defaults = config::default_global_config();
    let backup_dir = paths.codeness_home.join("backups");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let global = config::load_global_config(&global_file, &defaults, &backup_dir, now_ms).config;
    let config_default_enabled = global
        .get("claudeInChromeDefaultEnabled")
        .and_then(serde_json::Value::as_bool);
    let cached_extension_installed = global
        .get("cachedChromeExtensionInstalled")
        .and_then(serde_json::Value::as_bool);
    let feature_enabled = global
        .get("cachedGrowthBookFeatures")
        .and_then(|features| features.get("tengu_chrome_auto_enable"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let subscriber = auth::stored_subscriber_flags_from_process().0;
    let is_ant = std::env::var("USER_TYPE").is_ok_and(|value| value == "ant");
    let non_interactive = session_is_non_interactive(options, io::stdout().is_terminal());
    let mut env = |name: &str| std::env::var(name).ok();
    let mut scan = || live_chrome_extension_installed(is_ant);
    let mut save_positive =
        || save_cached_chrome_extension_installed(&global_file, &defaults, &backup_dir, now_ms);
    let config_home = paths.codeness_home.clone();
    let mut setup = || {
        let exec_path = std::env::current_exe().map_err(|error| error.to_string())?;
        Ok(chrome::setup_claude_in_chrome_live(
            &exec_path,
            &config_home,
            session_bypass_permissions,
        ))
    };
    let wiring = chrome::chrome_startup_wiring(
        chrome::ChromeStartupInputs {
            chrome_flag: if options.chrome {
                Some(true)
            } else {
                options.no_chrome.then_some(false)
            },
            non_interactive,
            subscriber,
            is_ant,
            config_default_enabled,
            cached_extension_installed,
            feature_enabled,
            env: &mut env,
            scan: &mut scan,
            save_positive: &mut save_positive,
        },
        &mut setup,
        &mut |message: &str| log_debug(message),
    )
    .map_err(|_| anyhow::Error::new(ChromeSetupFailure))?;
    let Some(wiring) = wiring else {
        return Ok(None);
    };
    for tool in &wiring.allowed_tools {
        if !options.allowed_tools.contains(tool) {
            options.allowed_tools.push(tool.clone());
        }
    }
    Ok(Some(ChromeStartup {
        entry: mcp::McpServerEntry::Stdio(mcp::McpServerConfig {
            name: wiring.mcp_server.name.to_owned(),
            transport: mcp::StdioConfig {
                command: wiring.mcp_server.command,
                args: wiring.mcp_server.args,
                env: wiring.mcp_server.env.into_iter().collect(),
            },
            scope: Some(mcp::McpScope::Dynamic),
        }),
        allowed_tools: wiring.allowed_tools,
        prompt_append: wiring.prompt_append.to_owned(),
    }))
}

/// What [`resolve_chrome_startup`] hands to the registry.
struct ChromeStartup {
    /// The `dynamic` stdio entry, merged into the startup MCP set.
    entry: mcp::McpServerEntry,
    /// The setup-generated `--allowed-tools` grants (explicit arm only). Kept
    /// separate from `options.allowed_tools` so `tool_permissions` can exempt
    /// them from the user-typo validation: they are generated names, and the
    /// server may not be reachable in this run (the `--claude-in-chrome-mcp`
    /// stub), where `validate_rule` would otherwise abort startup.
    allowed_tools: Vec<String>,
    /// `BASE_CHROME_PROMPT` or the skill hint, merged by
    /// [`configure_session_prompt`].
    prompt_append: String,
}

/// Legacy's fatal explicit-setup error (`main.tsx:1565`), carried as its own
/// type so `main` prints the legacy line `Error: Failed to run with Claude in
/// Chrome.` instead of the generic `codeness:` prefix.
#[derive(Debug)]
struct ChromeSetupFailure;

impl std::fmt::Display for ChromeSetupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Failed to run with Claude in Chrome.")
    }
}

impl std::error::Error for ChromeSetupFailure {}

/// `isChromeExtensionInstalledPortable()` over this machine's browser profiles
/// (`setupPortable.ts:147-224`). An aborted scan is `false`, legacy's own
/// collapse at `setup.ts:399`.
fn live_chrome_extension_installed(is_ant: bool) -> bool {
    let Some(home) = config::home_dir() else {
        return false;
    };
    let paths = chrome::all_browser_data_paths(chrome::ChromePlatform::current(), &home);
    chrome::detect_extension_installation(
        &paths,
        chrome::list_directory_entries,
        chrome::list_extension_dir,
        is_ant,
    )
    .map(|scan| scan.is_installed)
    .unwrap_or(false)
}

/// `isChromeExtensionInstalled_CACHED_MAY_BE_STALE`'s persistence half
/// (`setup.ts:364-378`): only a positive detection is written, and only when
/// the stored value differs. The save failure is ignored, as legacy's
/// `saveGlobalConfig` rejection is inside a `void` promise.
fn save_cached_chrome_extension_installed(
    global_file: &std::path::Path,
    defaults: &serde_json::Value,
    backup_dir: &std::path::Path,
    now_ms: u64,
) {
    let _ = now_ms;
    let _ = config::update_global_config(global_file, defaults, Some(backup_dir), |config| {
        config["cachedChromeExtensionInstalled"] = serde_json::Value::Bool(true);
        Ok(())
    });
}

/// Resolve the credential half of `--teleport` from the same persisted
/// account record `/login` writes, then run the headless teleport host.
///
/// `PolicyState::default()` is ineligible, which is legacy's fail-open path
/// when no policy-limits cache has been fetched; this CLI has no startup
/// policy fetch, so there is no cached restrictions map to consult. The
/// function returns the legacy-formatted line on failure so the caller can
/// print it verbatim and exit 1.
fn run_teleport_headless(
    session_id: &str,
    options: &cli_args::Options,
) -> std::result::Result<teleport::HeadlessTeleport, String> {
    let cwd = std::env::current_dir().map_err(|error| format!("Error: {error}\n"))?;
    let state = commands::SlashState::resolve(&cwd, None, options.model.as_deref())
        .map_err(|error| format!("Error: {error}\n"))?;
    let credentials = state.credentials.unwrap_or_default();
    let transport = teleport::TeleportClient::new().map_err(|error| format!("Error: {error}\n"))?;
    let policy = policy_limits::PolicyState::default();
    let policy_allowed =
        policy_limits::is_policy_allowed_cached(&policy, "allow_remote_sessions", false);
    let request = teleport::HeadlessTeleportRequest {
        session_id,
        base_api_url: teleport::PROD_BASE_API_URL,
        access_token: credentials.oauth_token.as_deref(),
        org_uuid: credentials.organization_uuid.as_deref(),
        policy_allowed,
        after_last_compact: config::is_env_truthy(
            &std::env::var("CLAUDE_AFTER_LAST_COMPACT").unwrap_or_default(),
        ),
        cwd: &cwd,
    };
    teleport::run_headless_teleport(
        &transport,
        &teleport::RealGitRunner,
        &request,
        |_step| {},
        |line| log_debug(&line),
    )
    .map_err(|error| error.formatted_message)
}

/// `--remote "<description>"` (`src/main.tsx:3407-3460`): create a Claude Code
/// Web session and print the legacy three lines. This is the caller the
/// `teleport_to_remote_with_error_handling` export was missing; the transport,
/// environment selection and request body are the tested
/// [`teleport::teleport_to_remote`] path, and the real backend remains
/// UNVERIFIED in this environment.
fn run_remote_create(
    description: &str,
    options: &cli_args::Options,
) -> std::result::Result<(), String> {
    if description.trim().is_empty() {
        return Err(
            "Error: --remote requires a description.\nUsage: claude --remote \"your task description\"\n"
                .to_string(),
        );
    }
    let cwd = std::env::current_dir().map_err(|error| format!("Error: {error}\n"))?;
    let state = commands::SlashState::resolve(&cwd, None, options.model.as_deref())
        .map_err(|error| format!("Error: {error}\n"))?;
    let credentials = state.credentials.unwrap_or_default();
    let policy = policy_limits::PolicyState::default();
    if !policy_limits::is_policy_allowed_cached(&policy, "allow_remote_sessions", false) {
        return Err(
            "Error: Remote sessions are disabled by your organization's policy.\n".to_string(),
        );
    }
    let transport = teleport::TeleportClient::new().map_err(|error| format!("Error: {error}\n"))?;
    let repository = teleport::detect_current_repository(&teleport::RealGitRunner, &cwd);
    let branch = teleport::current_branch(&teleport::RealGitRunner, &cwd);
    let branch = (!branch.trim().is_empty()).then_some(branch);
    let context = teleport::TeleportCreateContext {
        base_api_url: teleport::PROD_BASE_API_URL.to_string(),
        access_token: credentials.oauth_token.clone(),
        org_uuid: credentials.organization_uuid.clone(),
        session_id: String::new(),
        repository,
        default_branch: branch.clone(),
        environments: None,
        default_environment_id: None,
        main_loop_model: options.model.clone(),
        bundle_file_id: None,
        bundle_fail_message: None,
    };
    let remote_options =
        remote_create_options(description, branch.as_deref(), options.model.clone());
    let Some(created) = teleport::teleport_to_remote_with_error_handling(
        &transport,
        &context,
        &remote_options,
        |message| eprint!("{message}"),
        |message| eprint!("{message}"),
        |line| log_debug(&line),
    ) else {
        return Err("Error: Unable to create remote session\n".to_string());
    };
    println!("Created remote session: {}", created.title);
    println!(
        "View: {}?m=0",
        attribution::remote_session_url(&created.id, None, true)
    );
    println!("Resume with: claude --teleport {}", created.id);
    Ok(())
}

/// `persistFileSnapshotIfRemote` (`plans.ts:360-397`): the remote-only
/// transcript WRITER. A CCR session's local plan file does not survive pod
/// recycling, so the plan is appended as a `file_snapshot` system entry that
/// `plans::plan_for_resume` can recover. Local sessions return without writing
/// — their plan file persists.
///
/// Legacy calls this fire-and-forget from `normalizeToolInput` before the
/// ExitPlanMode permission decision and again after an edited plan is written
/// (`ExitPlanModeV2Tool.ts:256-261`, `src/utils/api.ts:578`); those call sites
/// live in the tool layer, outside this module's plan wiring. Returns whether
/// an entry was appended; the caller owns saving the session, as legacy's
/// `recordTranscript` writes the JSONL immediately.
fn persist_file_snapshot_if_remote(
    session: &mut Session,
    plan_path: Option<&std::path::Path>,
    remote: bool,
) -> bool {
    if !remote {
        return false;
    }
    let Some(plan_path) = plan_path else {
        return false;
    };
    let Some(plan) = plans::read_plan_file(plan_path) else {
        return false;
    };
    session.append_transcript_entry(file_snapshot_entry(plan_path, &plan));
    true
}

/// The `SystemFileSnapshotMessage` (`plans.ts:381-390`) as a transcript entry.
fn file_snapshot_entry(plan_path: &std::path::Path, plan: &str) -> session_jsonl::TranscriptEntry {
    let timestamp = crate::attachments::now_iso8601();
    let uuid = api::new_uuid();
    let raw = serde_json::json!({
        "type": "system",
        "subtype": "file_snapshot",
        "content": "File snapshot",
        "level": "info",
        "isMeta": true,
        "timestamp": timestamp.clone(),
        "uuid": uuid.clone(),
        "snapshotFiles": [{
            "key": "plan",
            "path": plan_path.to_string_lossy(),
            "content": plan,
        }],
    });
    session_jsonl::TranscriptEntry {
        kind: session_jsonl::EntryKind::System,
        uuid: Some(uuid),
        parent_uuid: None,
        logical_parent_uuid: None,
        session_id: None,
        cwd: None,
        timestamp: Some(timestamp),
        git_branch: None,
        version: None,
        user_type: None,
        entrypoint: None,
        slug: None,
        is_sidechain: false,
        is_meta: true,
        is_compact_summary: false,
        level: Some("info".to_owned()),
        subtype: Some("file_snapshot".to_owned()),
        agent_id: None,
        message_id: None,
        forked_from: None,
        compact_metadata: None,
        blocks: Vec::new(),
        raw,
    }
}































































/// The option shape legacy builds for `teleportToRemote` from `--remote`
/// (`src/main.tsx:3430`). Kept pure so the field mapping is testable without a
/// server: the repository is passed as the source, not a seed bundle.
fn remote_create_options(
    description: &str,
    branch: Option<&str>,
    model: Option<String>,
) -> teleport::TeleportToRemoteOptions {
    teleport::TeleportToRemoteOptions {
        initial_message: Some(description.to_owned()),
        branch_name: branch.map(str::to_owned),
        title: None,
        description: Some(description.to_owned()),
        model,
        permission_mode: None,
        ultraplan: false,
        use_default_environment: true,
        environment_id: None,
        environment_variables: std::collections::BTreeMap::new(),
        use_bundle: false,
        skip_bundle: true,
        reuse_outcome_branch: None,
        github_pr: None,
    }
}

fn run() -> Result<()> {
    // Legacy print mode never registers remote-control as a subcommand. Its
    // optional name is consumed by the ordinary parser (src/main.tsx:3891-95).
    let argv: Vec<String> = std::env::args().collect();
    if let Some(rewritten) = commands::remote_control_print_argv(&argv) {
        return run_with_argv(rewritten);
    }
    run_with_argv(argv)
}

fn run_with_argv(argv: Vec<String>) -> Result<()> {
    let mut argv = argv;
    if let Some(error) = cli_args::strict_automation_value_preflight(&argv) {
        return Err(error.into());
    }
    use startup_dispatch::StartupDispatch;
    match startup_dispatch::decide(&argv, |candidate| {
        matches!(
            cli_args::help_request_prefix(candidate),
            Some(cli_args::EarlyExit::Help { ref path, .. }) if path.is_empty()
        )
    }) {
        StartupDispatch::BuildInfo => {
            print!("{}", bootstrap::build_info());
            return Ok(());
        }
        // `assistant` is the legacy alias for remote-control, but clap resolves
        // aliases to the canonical variant before dispatch and therefore cannot
        // preserve the alias-specific error stream contract. Handle its help
        // request before parsing so it reports the connection usage on stderr
        // instead of emitting the remote-control help block on stdout.
        StartupDispatch::AssistantHelpRefusal => {
            bail!("usage: codeness remote-control connect <URL>");
        }
        // Legacy answers a top-level help request before its parser or any action
        // runs, and the flag's position relative to a subcommand decides which
        // page: the static 8-command page here, a verb's own page when the verb
        // comes first. `--help-all` is this port's hidden way to ask for the
        // expanded clap page that still lists every declared command.
        StartupDispatch::ExpandedHelp => {
            print!("{}", cli_args::render_help_for_path(&argv[0], &[], true));
            return Ok(());
        }
        StartupDispatch::TopLevelHelp { print_mode } => {
            if print_mode {
                print!("{}", commands::top_level_print_help());
            } else {
                print!("{}", commands::top_level_help());
            }
            return Ok(());
        }
        StartupDispatch::Continue => {}
    }
    // Legacy applies `--bare` (CLAUDE_CODE_SIMPLE) during module evaluation, so
    // feature gates that read the environment at import time still see it.
    bootstrap::apply_env_overrides(&argv);
    // Legacy stamps the client type before `run()` (`src/main.tsx:821`); every
    // downstream env reader (user agent, beta gates, question preview format,
    // client surface) sees this value, so it must exist before any dispatch.
    initialize_entrypoint(&argv);
    if let Some((root, id, args)) = bootstrap::background_worker_args(&argv)? {
        let shutdown = lifecycle::ShutdownController::install()?;
        let registry = lifecycle::BackgroundSessionRegistry::new(root)?;
        let status = lifecycle::run_background_worker(
            &registry,
            &std::env::current_exe()?,
            &id,
            &args,
            &shutdown,
        )?;
        std::process::exit(status);
    }
    // `src/entrypoints/cli.tsx:277-279`: legacy rewrites a standalone
    // `--update`/`--upgrade` into the `update` subcommand before the CLI loads,
    // so the real command runs instead of a service fast path. Do the same
    // before classification; the second `apply_rewrites` below stays a no-op.
    bootstrap::apply_rewrites(&mut argv);
    let target = classify(&argv);
    // `--handle-uri` (`src/main.tsx:653-666`): the OS protocol handler's
    // trampoline runs before full init, parses the URI and re-executes the
    // current binary in the resolved cwd through the `--prefill` seam. Legacy
    // scans `process.argv` rather than a fixed position, and a missing value
    // falls through to the normal parser (clap then reports it). Other
    // classified fast paths keep their legacy precedence.
    if target == DispatchTarget::Main
        && let Some(exit_code) = deep_link::handle_uri_from_argv(&argv)
    {
        std::process::exit(exit_code);
    }
    if target == DispatchTarget::Version {
        // Legacy evaluates `eagerLoadSettings()` before commander reaches its
        // version option. An invalid `--setting-sources` therefore exits 1 even
        // when a later `--version` would otherwise short-circuit validation.
        // Keep this narrow: legal values still print the version, and unrelated
        // relation errors retain commander's version-first precedence.
        if let Some(message) = validation::eager_setting_sources_error(&argv) {
            eprintln!("{message}");
            std::process::exit(1);
        }
        // Two measured spellings: the zero-import fast path owns the bare
        // `--version`, commander's label owns every other shape.
        println!("{}", bootstrap::version_line_for(&argv));
        return Ok(());
    }
    if target == DispatchTarget::DumpSystemPrompt {
        return dump_system_prompt(&argv);
    }
    let shutdown = lifecycle::ShutdownController::install()?;
    if shutdown.requested() {
        bail!("shutdown requested before startup completed");
    }
    if target == DispatchTarget::DaemonWorker {
        let spec = bootstrap::DaemonWorkerSpec::parse(&argv)?;
        let args: Vec<String> = argv.iter().skip(2).cloned().collect();
        std::process::exit(lifecycle::run_daemon_worker(&spec.kind, &args, &shutdown)?);
    }
    if target == DispatchTarget::Daemon {
        return dispatch_daemon(&argv, &shutdown);
    }
    // `--chrome-native-host`: Chrome spawns this as a child and talks to it over
    // stdio length-prefixed frames while it serves local MCP clients on a socket.
    // It runs until stdin EOF (legacy's `end` event), which the host reports as a
    // `ChromeHostRun { end }`, not an error — so a clean EOF is exit 0, and only a
    // real I/O failure propagates. Owns no shutdown here: `ChromeHost::stop` is
    // already driven at the EOF inside the entry function.
    if target == DispatchTarget::ChromeNativeHost {
        chrome::block_on_chrome_native_host(chrome::ChromeHostConfig::current())?;
        return Ok(());
    }
    // `--computer-use-mcp`: the computer-use MCP server subprocess entry
    // (`src/entrypoints/cli.tsx:86` → `runComputerUseMcpServer`,
    // `@ant/computer-use-mcp/src/mcpServer.ts:85-106`). Legacy spawns this only
    // when a client does NOT run the server in-process; the default in-process
    // path (`client.ts:921-938`) bypasses it. It serves the same wire either way,
    // so this reproduces the subprocess's `server.connect(StdioServerTransport())`
    // over stdio. The tool surface comes from `computer_use::setup`
    // (`mcpServer.ts:68-72`): the executor's capabilities + the frozen coordinate
    // gate, with no installed-app enumeration (matching the software fallback
    // when `tryGetInstalledAppNames` times out or fails).
    if target == DispatchTarget::ComputerUse {
        let capabilities = computer_use::common::cli_cu_capabilities(None);
        let caps = computer_use::tool_definitions::ToolCapabilities::new(
            capabilities.screenshot_filtering,
            capabilities.platform,
            // `executor.ts:400-403` does not set `teachMode`; falsy.
            false,
        );
        mcp::cu_serve_stdio(
            &caps,
            computer_use::gates::get_chicago_coordinate_mode(),
            None,
        )?;
        return Ok(());
    }
    if target != DispatchTarget::Main {
        return dispatch_fast_path(target, &argv);
    }
    apply_rewrites(&mut argv);
    // Legacy rewrites a `cc://`/`cc+unix://` operand into the `open`
    // subcommand for `-p` (`src/main.tsx:618-647`). The Rust TUI has no
    // direct-connect host, so the interactive half is a named refusal rather
    // than treating the URL as a model prompt.
    match direct_connect::rewrite_connect_argv(&argv) {
        direct_connect::ConnectArgvRewrite::NotConnect => {}
        direct_connect::ConnectArgvRewrite::Headless(rewritten) => argv = rewritten,
        direct_connect::ConnectArgvRewrite::Interactive { url } => {
            eprintln!(
                "codeness: direct-connect interactive mode is not migrated; rerun with -p or use `codeness open {url} -p <PROMPT>`"
            );
            std::process::exit(1);
        }
    }
    let (mut options, explicit_flags) = match cli_args::parse_with_explicit(&argv) {
        Ok(parsed) => parsed,
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayVersion => {
            // Legacy's commander prints the bare label
            // `0.1.0-legacy (Claude Code)` with no program-name prefix; clap's
            // rendered `DisplayVersion` error is `"{display_name} {version}\n"`,
            // so print the label directly (one trailing newline, as clap's
            // rendering and legacy both emit).
            println!("{}", cli_args::commander_version_line_text());
            return Ok(());
        }
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayHelp => {
            // Commander resolves `--version` during option scanning, before its
            // deferred help check, so `--help --version` prints the version in
            // legacy even though `--help` comes first. clap lets the first
            // help token win, so re-check the argv order here too.
            //
            // The rendered page comes from `render_help_for_path` rather than
            // this error's own `Display`: while parsing, clap can pin the help
            // to a subcommand it happened to reach (`hello mcp --help` answered
            // mcp's 45-byte stub), where legacy's `_outputHelpIfRequested` sees
            // the operand `hello` first and prints the top-level page.
            match cli_args::help_request_prefix(&argv) {
                Some(cli_args::EarlyExit::Version) => {
                    println!("{}", cli_args::commander_version_line_text());
                }
                Some(cli_args::EarlyExit::Help { path, long }) => {
                    print!("{}", cli_args::render_help_for_path(&argv[0], &path, long));
                }
                None => print!("{error}"),
            }
            return Ok(());
        }
        Err(error) => {
            // Commander parses lazily and short-circuits on `--help`, so a help
            // request AFTER a bad token still prints help and exits 0 there
            // (`legacy --bogus --help` → rc 0). clap validates the whole argv
            // first. Measured matrix and the `--`/value-position rules:
            // `cli_args::help_request_prefix`.
            match cli_args::help_request_prefix(&argv) {
                Some(cli_args::EarlyExit::Version) => {
                    println!("{}", cli_args::commander_version_line_text());
                    return Ok(());
                }
                Some(cli_args::EarlyExit::Help { path, long }) => {
                    // The same bytes the triggering spelling prints; see
                    // `render_help_for_path`.
                    print!("{}", cli_args::render_help_for_path(&argv[0], &path, long));
                    return Ok(());
                }
                // Any other error keeps its own diagnostic: a bad value on an
                // earlier flag must win exactly where it does today. Exit 1
                // matches how `main` maps a clap error to legacy's rc.
                None => return Err(error.into()),
            }
        }
    };
    // Remote update is unavailable in a source-only build. Keep help/argument
    // handling, but refuse before startup creates or repairs configuration.
    if let Some(command) = options.command.as_ref()
        && let cli_args::Command::Update(args) = command
        && args.args.first().map(String::as_str) != Some("--local")
    {
        return dispatch_command(command, &shutdown, &options);
    }
    skills::set_skills_disabled(options.disable_slash_commands);
    skills::install_bundled_skill_catalog(options.bundled_skill_catalog.as_deref())?;
    // A process-based teammate is spawned with its identity on argv. The
    // `get_agent_id`/`get_team_name` readers fall back to the environment, so
    // publish it before any turn; the pane's inherited-env list forwards the
    // id/team pair to grandchildren.
    unsafe {
        if let Some(value) = options.agent_id.as_deref() {
            std::env::set_var(swarm::AGENT_ID_ENV_VAR, value);
        }
        if let Some(value) = options.agent_name.as_deref() {
            std::env::set_var(swarm::AGENT_NAME_ENV_VAR, value);
        }
        if let Some(value) = options.team_name.as_deref() {
            std::env::set_var(swarm::TEAM_NAME_ENV_VAR, value);
        }
        if let Some(value) = options.agent_color.as_deref() {
            std::env::set_var(swarm::TEAMMATE_COLOR_ENV_VAR, value);
        }
        if let Some(value) = options.parent_session_id.as_deref() {
            std::env::set_var(swarm::PARENT_SESSION_ID_ENV_VAR, value);
        }
        if options.plan_mode_required {
            std::env::set_var(swarm::PLAN_MODE_REQUIRED_ENV_VAR, "1");
        }
    }
    // The mcp refusals below answer before any settings, trust or session
    // work, which is where commander answers them. They cannot live in the mcp
    // grammar's normal entry: clap consumes the literal `--` before
    // `GenericArgs` sees it, and `mcp help <unknown>` is a parent-page fallback
    // the grammar reports as an unknown command instead. The arity decision
    // itself is mcp.rs's [`mcp::parent_operand_refusal`], so both callers ask
    // one question.
    if let Some(refusal) = mcp_legacy_refusal(&argv, options.command.as_ref()) {
        match refusal {
            McpLegacyRefusal::UnknownCommand(name) => {
                eprintln!("{}", mcp::unknown_command_message(&name));
                std::process::exit(1);
            }
            McpLegacyRefusal::Parse(error) => {
                eprintln!("{}", error.message());
                std::process::exit(1);
            }
            McpLegacyRefusal::ParentHelpStdout => {
                print!("{}", mcp::mcp_parent_help("codeness"));
                return Ok(());
            }
            McpLegacyRefusal::ParentHelpStderr => {
                eprint!("{}", mcp::mcp_parent_help("codeness"));
                std::process::exit(1);
            }
        }
    }
    // Legacy folds the config leg into the flag before anything else reads
    // it (`options.verbose ?? getGlobalConfig().verbose`, `src/main.tsx:1133`,
    // consumed by the print flow at `src/cli/print.ts:787-793`): the
    // stream-json gate in `validation::validate` therefore sees the EFFECTIVE
    // value, so a config-level `verbose: true` satisfies it without the flag.
    // `Options` is mutable here, so normalise in place.
    options.verbose = options.effective_verbose(global_config_verbose());
    // `--sdk-url` promotion (`src/main.tsx:1242-1257`). It must run BEFORE
    // `validation::validate`: legacy promotes the formats while normalizing
    // options, then `src/main.tsx:1836` judges the POST-promotion pair, so an
    // explicit `--input-format text` still reaches the refusal instead of
    // being overwritten here.
    options.apply_sdk_url_defaults(explicit_flags);
    if options.sdk_url_enabled()
        && (options.input_format != InputFormat::StreamJson
            || options.output_format != OutputFormat::StreamJson)
    {
        return Err(validation::ValidationError::plain(
            print_io::PrintIoRefusal::SDK_URL_REQUIRES_STREAM_JSON
                .validation_message()
                .to_string(),
        )
        .into());
    }
    // A variadic flag (`--mcp-config`) can swallow the `[prompt]` positional
    // (`-p --mcp-config cfg.json hello`); rescue it before the missing-input
    // gate reads `prompt_text()`. See `cli_args::Options::rescue_swallowed_prompt`.
    options.rescue_swallowed_prompt();
    validation::validate(&options)?;
    // `--advisor <model>` (`src/main.tsx:2119-2144`): legacy validates and
    // records the session's advisor after model resolution, before any turn
    // runs. The gate (`CODENESS_ADVISOR_ALLOWED`, the `tengu_sage_compass`
    // stand-in), both legacy refusals and the `advisorModel` write live in
    // `commands::apply_advisor_flag`; legacy writes its message bare to
    // stderr and exits 1, so print it the same way (do not prefix it).
    if let Some(advisor) = options.advisor.as_deref() {
        let cwd = std::env::current_dir()?;
        let state = commands::SlashState::resolve(&cwd, None, options.model.as_deref())?;
        if let Err(message) = commands::apply_advisor_flag(&state, Some(advisor)) {
            eprintln!("{message}");
            std::process::exit(1);
        }
    }
    // `--print` with neither stdin nor a prompt argument (`src/cli/print.ts:779-785`).
    // This must run BEFORE `Settings::load`: the credential gate loads settings and
    // would otherwise print `set CODENESS_API_KEY, …` for a run that never had input
    // to send, so the user is told to fix the wrong thing. Legacy refuses at its own
    // print gate and never reaches authorization.
    //
    // The stdin probe drains stdin to EOF on this thread (legacy
    // `getInputPrompt` full-drain, `src/main.tsx:863-886`), so a pipe held open
    // with no data blocks until the writer reaches EOF — the same behaviour as
    // the later `read_prompt` drain. The 250 ms argument is retained for
    // call-site stability and ignored by `read_print_stdin`.
    let (stdin_input, stdin_data) = if options.print {
        print_io::read_print_stdin(options.input_format, std::time::Duration::from_millis(250))
    } else {
        (print_io::StdinInput::Tty, String::new())
    };
    if options.print && !options.sdk_url_enabled() {
        let prompt_text = options.prompt_text();
        let prompt_text = if prompt_text.trim().is_empty() && !stdin_data.is_empty() {
            stdin_data.clone()
        } else {
            prompt_text
        };
        if let Some(refusal) = print_io::missing_input_gate(
            true,
            Some(prompt_text.as_str()),
            options.input_format,
            options.resume.as_deref(),
            stdin_input,
        ) {
            return Err(validation::ValidationError::plain(
                refusal.validation_message().to_string(),
            )
            .into());
        }
    }
    // Debug logging is armed as soon as parsing settles (legacy's `init()`
    // runs from commander's `preAction`, `src/main.tsx:913-922`): everything
    // after this point can call `log_debug`. `--mcp-debug` is excluded by
    // construction — `debug_enabled` deliberately omits it.
    init_debug_logging(&options);
    log_debug("debug logging initialized");
    // `--setting-sources` gates which setting sources load; legacy calls
    // `setAllowedSettingSources` only when the flag is present
    // (src/main.tsx:510-513), and an explicit '' means policy + flag only.
    if let Some(value) = options.setting_sources.as_deref() {
        match config::parse_setting_sources_flag(value) {
            Ok(sources) => config::set_allowed_setting_sources(&sources),
            Err(message) => {
                // Legacy prints the site-specific wrapper verbatim and exits 1
                // (`src/main.tsx:489-495`):
                // `Error processing --setting-sources: {message}`.
                eprintln!("Error processing --setting-sources: {message}");
                std::process::exit(1);
            }
        }
    }
    let startup_environment = startup_environment::StartupEnvironment::capture();
    let session_automation = if options.command.is_none()
        && options.migrate_session.is_none()
        && !options.import_legacy_providers
    {
        let stream_input_non_interactive = headless_policy::stream_json_input_is_non_interactive(
            options.input_format == InputFormat::StreamJson,
            io::stdin().is_terminal(),
        );
        let non_interactive = session_is_non_interactive(&options, io::stdout().is_terminal())
            || stream_input_non_interactive;
        let mode = headless_policy::automation_mode_for_session(
            options.strict_automation,
            startup_environment.strict_automation(),
            non_interactive,
        )?;
        Some((mode, non_interactive, stream_input_non_interactive))
    } else {
        None
    };
    // Strict untrusted sessions roll this snapshot back after trust resolves, then
    // replay only caller-enabled trusted sources. Other modes keep legacy ordering.
    let strict_environment = session_automation
        .as_ref()
        .is_some_and(|(mode, _, _)| *mode == headless_policy::AutomationMode::Strict)
        .then(process_environment_snapshot);
    // STAGE 1 of settings.env — the PRE-TRUST apply. Legacy calls
    // `applySafeConfigEnvironmentVariables()` inside `init()`
    // (src/entrypoints/init.ts:74), and `init()` is memoized and run from
    // commander's `preAction` hook (src/main.tsx:913 → :922). Commander 13 walks
    // those hooks over `_getCommandAndAncestors()` for EVERY action, subcommands
    // included (node_modules/commander/lib/command.js:1481-1491, invoked at
    // :1584) — so this is the one env stage that also covers `codeness mcp …`,
    // `compact`, `provider` and `--migrate-session`, and it must sit here, before
    // the subcommand dispatch below, not in the session-start path.
    //
    // Two ordering constraints, both satisfied at this position:
    // * AFTER `set_allowed_setting_sources` above, because the trusted `user` leg
    //   is gated on that selection, so `--setting-sources ''` (isolation mode) is
    //   not clobbered by the user's own file (legacy gh#217, managedEnv.ts:141-146).
    // * BEFORE any provider resolution, because a `settings.env` that sets
    //   `ANTHROPIC_BASE_URL`/`CODENESS_MODEL` is inert if applied after the read
    //   (`Settings::load` below; `commands::provider_command_with_options` for the
    //   subcommand path).
    //
    // What it applies is the security half of the split: trusted scopes
    // (user/flag/policy) in FULL — a user or IT admin may point
    // `ANTHROPIC_BASE_URL` anywhere — while the merged chain, the only leg that
    // can carry a project-scoped `.claude/settings.json` committed by somebody
    // else, contributes ONLY the `SAFE_ENV_VARS` allowlist. A project file
    // therefore cannot inject `PATH`/`LD_PRELOAD`/`ANTHROPIC_BASE_URL` before the
    // workspace is trusted. The full chain is stage 2 — see
    // `apply_full_settings_env_for_implicit_trust` (headless) and
    // `post_dialog_env_should_apply` (interactive).
    apply_safe_settings_env(&options, &startup_environment);
    // UI locale: `--locale` > `CODENESS_LANG`/`CODENESS_LOCALE` > persisted
    // `uiLanguage` > system locale > English. Install one process-wide manager
    // before subcommand dispatch and TUI startup so human-facing reports can
    // consult it. Structured output (JSON/stream-json) never reads translations.
    let locale =
        i18n::install_startup_locale(options.locale.as_deref(), options.settings.as_deref())?;
    log_debug(&format!(
        "ui locale: {} ({})",
        locale.locale.code(),
        locale.source.as_str()
    ));
    // Explicit legacy-config import (BLOCKERS B5, Option B): `--import-legacy-providers`
    // is a Rust-invented, user-invoked surface — legacy has no such flag
    // (its only provider surface is `/provider [info|use|add|rename|remove]`,
    // `src/commands/provider/provider.ts:128`). It must never fire from
    // startup or from SettingsResolver; only an explicit flag reaches it.
    // `--from <dir>` names an explicit legacy source and is the only way the
    // import may run into a pinned (isolated) CODENESS_CONFIG_DIR home.
    if options.import_legacy_providers {
        let from = options.import_legacy_from.clone();
        let yes = options.import_legacy_yes;
        return run_import_legacy_providers_flag(&from, yes);
    }
    // Legacy `preAction -> init()` creates the global config (and backs up an
    // existing document) for both service commands and sessions. This is
    // deliberately before subcommand dispatch; `runMigrations` happens later.
    match config::SettingsPaths::resolve_with_settings(options.settings.as_deref()) {
        Ok(paths) => {
            if let Err(error) = config::initialize_startup_global_config(&paths) {
                eprintln!("codeness: could not initialize startup global config: {error:#}");
            }
        }
        Err(_) => {
            // The resolver error can contain a user-supplied settings path.
            // Report the skipped initialization without echoing that path.
            eprintln!("codeness: could not resolve startup settings paths; global config initialization skipped");
        }
    }
    if let Some(command) = &options.command {
        if let cli_args::Command::Provider(args) = command {
            // `provider`/`compact` are intercepted here, before `dispatch_command`,
            // so `-h`/`--help` never reaches the renderer in `dispatch_command`
            // on its own. Carry the same scan as `subcommand_help_text` (any
            // token after the verb, `--help` or `-h`) so the bytes stay the
            // single authored copy in `commands.rs` (r94-cli; clap's stub was
            // disabled on both variants in `cli_args.rs`).
            if let Some(text) = commands::subcommand_help_text("provider", args) {
                print!("{text}");
                return Ok(());
            }
            return commands::provider_command_with_options(args, &options);
        }
        if let cli_args::Command::Compact(args) = command {
            if let Some(text) = commands::subcommand_help_text("compact", args) {
                print!("{text}");
                return Ok(());
            }
            return compact_command(&options, args, &shutdown);
        }
        return dispatch_command(command, &shutdown, &options);
    }
    if let Some(source) = &options.migrate_session {
        return migrate_session(&options, source);
    }
    let (automation_mode, non_interactive, stream_input_non_interactive) = session_automation
        .expect("the session path resolves its automation mode before settings.env");
    let trust = if non_interactive && automation_mode == headless_policy::AutomationMode::Strict {
        match permissions::workspace_trust::persisted_trust_for_cwd() {
            permissions::workspace_trust::WorkspaceTrust::Trusted => {
                headless_policy::TrustState::Trusted
            }
            permissions::workspace_trust::WorkspaceTrust::Untrusted => {
                headless_policy::TrustState::Untrusted
            }
            permissions::workspace_trust::WorkspaceTrust::Unknown => {
                headless_policy::TrustState::Unknown
            }
        }
    } else {
        headless_policy::TrustState::Unknown
    };
    let startup_policy =
        match headless_policy::evaluate_startup(automation_mode, non_interactive, trust) {
            Ok(policy) => policy,
            Err(error) => {
                if let Some(snapshot) = &strict_environment {
                    restore_process_environment(snapshot);
                }
                return Err(error.into());
            }
        };
    skills::set_workspace_skill_shell_allowed(startup_policy.executable_extensions.is_approved());
    if startup_policy.trusted_settings_only {
        if let Some(snapshot) = &strict_environment {
            restore_process_environment(snapshot);
        }
        let mut allowed = config::allowed_setting_sources();
        allowed.retain(|source| {
            matches!(
                source,
                config::SettingSource::User
                    | config::SettingSource::Flag
                    | config::SettingSource::Policy
            )
        });
        config::set_allowed_setting_sources(&allowed);
        apply_safe_settings_env(&options, &startup_environment);
    }
    if non_interactive && automation_mode == headless_policy::AutomationMode::Strict {
        crate::lifecycle::windows_process::subprocess_env::install_strict_automation_from_process()
            .map_err(|error| headless_policy::PolicyError::configuration(error.to_string()))?;
    }
    if automation_mode == headless_policy::AutomationMode::Strict {
        for (capability, outcome) in startup_policy.decisions() {
            if !outcome.is_approved() {
                eprintln!(
                    "codeness: strict automation: {}: {} (workspace trust required)",
                    outcome.as_str(),
                    capability.as_str()
                );
            }
        }
    }
    // STAGE 2a — the POST-TRUST apply for a session that will never prompt.
    //
    // Legacy calls `applyConfigEnvironmentVariables()` (managedEnv.ts:189-202)
    // twice on the headless path, both inside the DEFAULT action and both gated
    // on the non-interactive flag: src/main.tsx:1958-1971 and :2591-2599 —
    // "Apply full environment variables in print mode since trust dialog is
    // bypassed … print mode is considered trusted", which is what the `-p` help
    // text promises at :982 (repeated at :363-364). So the gate here is the
    // non-interactivity predicate, NOT a prompt: placing the full apply only after
    // `resolve_workspace_trust_at_startup` would miss `-p` entirely, because that
    // path returns long before the trust call.
    //
    // Position, and the thread question it answers: this sits after the
    // subcommand/`--migrate-session` returns above — so paths legacy never gives
    // the full stage cannot reach it either — and before `active_plugin_dirs` and
    // the detached `plugin-orphan-cleanup` thread (spawned below, after this
    // call). That ordering is deliberate: at this point in `run()` NO other thread
    // of this process exists yet, so the `env::set_var` here has no concurrent
    // reader. It also means the sweep and any MCP child inherit what
    // `settings.env` set, matching legacy, where :1971 precedes plugin init at
    // :2565. The interactive stage 2b cannot make that claim — see the hazard note
    // there.
    //
    // KNOWN DIVERGENCE, recorded not hidden: legacy's headless call runs after
    // `setup()` has possibly chdir'd into a `--worktree` (src/setup.ts:254), so its
    // project leg reads the FINAL cwd's `.claude/settings.json`. This pass reads
    // the pre-chdir one; stage 2b re-applies after the chdir, so what provider
    // resolution finally sees is the final-cwd chain. Only `--worktree` runs
    // differ, and only in what the plugin sweep inherits.
    // Print/CCR user-settings download — legacy fires it at the top of
    // `runHeadless` (`src/cli/print.ts:510-515`) and joins the cached promise
    // before plugin install (`:1704-1719`). In this synchronous port the join
    // point is the call itself: it runs before `apply_full_settings_env` and
    // `active_plugin_dirs`, so a downloaded `enabledPlugins` /
    // `extraKnownMarketplaces` is visible to the same session. Both legacy
    // build literals measure FALSE in this tree, so the direction gate is
    // closed by default; when closed this is one env read and no file/network
    // work. Fail-open: a failed fetch leaves local settings untouched.
    if options.print
        && config::env_truthy("CLAUDE_CODE_REMOTE")
        && settings_sync::SettingsSyncGates::from_env().download
    {
        let _ = settings_sync::download_user_settings();
    }
    apply_full_settings_env_for_implicit_trust(&options, &startup_environment);
    let plugin_dirs = plugins::active_plugin_dirs(&options)?;
    // Legacy `src/main.tsx:2553-2572` skips plugin sync and orphan cleanup in
    // `--bare` mode (the two `active_plugin_dirs`/sweep callers below already
    // honour that), then fires the sweep without awaiting it in *both* the
    // headless and interactive branches -- it is bookkeeping that must not
    // delay the first turn. It runs after activation, so its Pass 1 sees the
    // markers that activation just wrote, and before any autoupdate could
    // orphan the version this session is using.
    if !options.bare {
        let sweep_root = std::env::var_os("CODENESS_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")));
        if let Some(root) = sweep_root {
            // Deliberately detached and never joined. Measured 2026-10-10
            // (`.tmp-vim-probe/sweep-exit-probe.ts`, resolution in
            // docs/MIGRATION-LOOP.md): legacy's headless exit path hard-exits
            // -- print.ts:971 `gracefulShutdownSync` -> gracefulShutdown.ts:522
            // `forceExit` -> `process.exit` -- so a pending sweep is cut short
            // there too. `void` alone keeps the Node loop alive, but the
            // explicit exit overrides that; joining here would make Rust wait
            // for a drain legacy never waits for.
            let _ = std::thread::Builder::new()
                .name("plugin-orphan-cleanup".to_owned())
                .spawn(move || {
                    plugins::cleanup_orphaned_plugin_versions_from_env(&root);
                });
            // Paste sweep — the once-per-process arm of legacy's housekeeping:
            // `startBackgroundHousekeeping()` -> `cleanupOldMessageFilesInBackground()`
            // -> `cleanupOldPastes(getCutoffDate())` (`src/utils/cleanup.ts:594`,
            // `src/utils/pasteStore.ts:76-104`). Pastes are pruned once per process,
            // never on the 24h interval — that interval recurs only the npm-cache +
            // versions sweep (`backgroundHousekeeping.ts:85-93`). Same detached shape
            // as the plugin sweep above; legacy's headless exit hard-exits, so a
            // pending sweep is cut short there too.
            crate::commands::spawn_paste_cleanup_sweep();
            // The once-per-process paste sweep (`cleanupOldPastes`,
            // `pasteStore.ts:76-104`, delivered through
            // `cleanupOldMessageFilesInBackground`'s `needsCleanup` arm,
            // `backgroundHousekeeping.ts:52-58`), after the legacy's
            // `DELAY_VERY_SLOW_OPERATIONS_THAT_HAPPEN_EVERY_SESSION` delay.
        }
    }
    // Auto needs an approval engine this CLI does not have. The check stays in
    // its historical position — before the worktree is created and before
    // settings load — so `--permission-mode auto` still fails with no side
    // effects, which is observable behavior today's suite relies on.
    //
    // `--dangerously-skip-permissions` is excluded because legacy pushes bypass
    // BEFORE the CLI mode (`permissionSetup.ts:725-742`), so on that
    // combination the resolved mode is bypass and nothing bails. The
    // complementary case — bypass disabled by settings, so the ordered scan
    // falls through to `auto` — is caught by the resolver's own bail once
    // settings are in scope; that one cannot live here, because the disable
    // flag is a settings value.
    if options.permission_mode == Some(PermissionMode::Auto)
        && !options.dangerously_skip_permissions
    {
        bail!("permission mode auto requires an approval engine");
    }
    let active_worktree_name = options.worktree.as_deref().map(|name| {
        if name.is_empty() {
            lifecycle::default_worktree_name()
        } else {
            name.to_owned()
        }
    });
    // `createWorktreeForSession` captures the launch directory as
    // `originalCwd` before it chdirs (`src/utils/worktree.ts:708-712`), and
    // setup saves the record after the chdir (`setup.ts:253-278`). The session
    // id does not exist yet — `SessionState::open` mints it and fills it in.
    let mut fresh_worktree: Option<session::PersistedWorktreeSession> = None;
    if let Some(name) = active_worktree_name.as_deref() {
        let repository = std::env::current_dir()?;
        // `_with_origin` returns the two record fields legacy captures
        // separately: `originalBranch` is read from the launch checkout before
        // anything is created (`getBranch()`, `src/utils/worktree.ts:739`) and
        // `originalHeadCommit` is the commit the worktree was branched from
        // (`:742`). `ExitWorktree`'s `remove` counts unmerged commits against
        // that baseline and fails closed without it
        // (`ExitWorktreeTool.ts:94-108`), so a fresh `--worktree` session could
        // `keep` but never `remove` while these were hard-coded `None`.
        let (worktree, origin) = lifecycle::create_git_worktree_with_origin(&repository, name)?;
        fresh_worktree = Some(session::PersistedWorktreeSession {
            original_cwd: repository.to_string_lossy().into_owned(),
            worktree_path: worktree.path.to_string_lossy().into_owned(),
            worktree_name: name.to_owned(),
            worktree_branch: (!worktree.branch.is_empty()).then_some(worktree.branch.clone()),
            original_branch: origin.original_branch,
            original_head_commit: origin.original_head_commit,
            session_id: String::new(),
            tmux_session_name: None,
            hook_based: false,
        });
        std::env::set_current_dir(&worktree.path).with_context(|| {
            format!("could not enter Rust worktree {}", worktree.path.display())
        })?;
    }
    // `--file` (`src/main.tsx:1311-1335`): resolve the startup download plan
    // before settings/credential resolution, because legacy's ingress-token
    // refusal is this block's own message and must not be pre-empted by the
    // API-key error. Legacy executes this block on the REPL path only; the
    // decision is mode-independent, so print mode gains the same startup files
    // instead of accepting the flag and ignoring it.
    if !options.file.is_empty() {
        let session_access_token = std::env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").ok();
        let remote_session_id = std::env::var("CLAUDE_CODE_REMOTE_SESSION_ID").ok();
        let file_session_id = api::process_session_id();
        let anthropic_base_url = std::env::var("ANTHROPIC_BASE_URL").ok();
        match files_api::plan_file_download(&files_api::FileDownloadInput {
            file: Some(&options.file),
            session_access_token: session_access_token.as_deref(),
            remote_session_id: remote_session_id.as_deref(),
            session_id: &file_session_id,
            anthropic_base_url: anthropic_base_url.as_deref(),
            oauth_base_api_url: files_api::DEFAULT_API_BASE_URL,
        }) {
            files_api::FileDownloadPlan::Skipped | files_api::FileDownloadPlan::NoValidSpecs => {}
            files_api::FileDownloadPlan::ExitWithError { message, exit_code } => {
                // `main.tsx:1318` writes this refusal through `chalk.red`; the
                // message already carries its `Error: ` prefix.
                eprint!("{}", refusal_line(&message, true));
                std::process::exit(exit_code);
            }
            files_api::FileDownloadPlan::Start { files, config } => {
                // Legacy awaits the download before the REPL renders
                // (`main.tsx:3713-3722`); this run is synchronous, so the
                // await is the call itself.
                let results = files_api::download_session_files(&files, &config);
                if let Some(warning) = files_api::download_failure_warning(&results) {
                    eprintln!("{warning}");
                }
            }
        }
    }
    // `--fallback-model` validation (`src/main.tsx:1342-1346`): a fallback
    // that names the main model would make the counted-third-529 switch a
    // no-op, so legacy refuses it up front, before settings and credentials.
    if let Some(fallback) = options.fallback_model.as_deref() {
        if let Some(model) = options.model.as_deref() {
            if fallback == model {
                eprint!(
                    "{}",
                    refusal_line(
                        "Error: Fallback model cannot be the same as the main model. Please specify a different model for --fallback-model.",
                        true
                    )
                );
                std::process::exit(1);
            }
        }
    }
    // `--teleport [session]` (`src/main.tsx:3510-3585`): a remote-session
    // resume. Legacy fetches the session, validates the repository and git
    // state, checks out the branch and only then resumes; this host performs
    // the same sequence here, before `Settings::load`, so settings and hooks
    // read the checked-out branch. The fetched transcript is held until
    // `SessionState::open` can own it (the apply block after `messages` is
    // initialized). A bare `--teleport` is legacy's Ink task picker; this
    // host has no picker, so it refuses by name rather than silently doing
    // nothing.
    let mut teleport_resume: Option<teleport::HeadlessTeleport> = None;
    if let Some(value) = options.teleport.as_deref() {
        match teleport::route_teleport_arg(value) {
            teleport::TeleportArg::Interactive => {
                eprintln!("{}", teleport::TELEPORT_INTERACTIVE_REFUSAL);
                std::process::exit(1);
            }
            teleport::TeleportArg::Session(session_id) => {
                match run_teleport_headless(session_id, &options) {
                    Ok(result) => teleport_resume = Some(result),
                    Err(message) => {
                        eprint!("{message}");
                        std::process::exit(1);
                    }
                }
            }
        }
    }
    // Legacy's remote branch sits on the interactive path and returns before
    // print mode runs (`src/main.tsx:2829`), so `--remote ... -p` parses as an
    // option and then continues as an ordinary headless session.
    if !session_is_non_interactive(&options, io::stdout().is_terminal())
        && let Some(description) = options.remote.as_deref().filter(|d| !d.is_empty())
    {
        match run_remote_create(description, &options) {
            Ok(()) => std::process::exit(0),
            Err(message) => {
                eprint!("{message}");
                std::process::exit(1);
            }
        }
    }
    let interactive_flow = !options.print && !stream_input_non_interactive;
    // `updateGithubRepoPathMapping` (`src/interactiveHelpers.tsx:175`): the
    // interactive host records the current clone as the repo's most-recent
    // path so teleport/deep-link can offer it first. Print mode skips it, as
    // legacy does. Failures are fire-and-forget.
    if !options.print
        && let Ok(paths) = config::SettingsPaths::resolve()
        && let Ok(cwd) = std::env::current_dir()
        && let Some(repository) =
            teleport::detect_current_repository(&teleport::RealGitRunner, &cwd)
        && let Some(root) = teleport::find_git_root(&cwd)
    {
        let repo = format!("{}/{}", repository.owner, repository.name);
        let _ = config::update_github_repo_path_mapping(&paths, &repo, &root);
    }
    // Fast-mode intent, legacy `getInitialFastModeSetting`
    // (`src/utils/fastMode.ts:149-165`): `persisted_fast_mode_intent()` plus
    // the install on the main client below. `ApiClient::with_fast_mode`
    // (`api.rs:2890`) carries the intent; `request()` writes `speed:"fast"`
    // plus the latched `fast-mode-2026-02-01` beta header while active.
    let persisted_fast_mode = persisted_fast_mode_intent();
    // `runMigrations()` (`src/main.tsx:326-349`): legacy fires it from
    // commander's memoized `preAction` hook (`:956`), so once per process, after
    // `init()` and before any session. Failures are swallowed on purpose —
    // every migrator wraps its body in try/catch so a broken migration must not
    // block startup (`migrateEnableAllProjectMcpServersToSettings.ts:113-117`).
    if let Ok(paths) = config::SettingsPaths::resolve_with_settings(options.settings.as_deref()) {
        let _ = config::run_startup_migrations(&paths);
    }
    // Legacy refuses to start when a sandbox is required but unavailable
    // (`src/cli/print.ts:598-626`, `src/screens/REPL.tsx:2349-2368`). Both modes
    // branch from here, so one call covers them. Silent/Warn are
    // behaviour-preserving; only Refuse changes anything, and only for a
    // deployment that set failIfUnavailable.
    crate::sandbox::apply_sandbox_startup_decision(
        &crate::sandbox::sandbox_startup_decision_for_host(options.settings.as_deref())?,
    );
    // Step 2 of DEFECT-sandbox-startup-gate: the per-command wrapper, reached
    // only for a session step 1 allowed to start. Reads the settings chain with
    // the SAME recipe `sandbox_startup_decision_for_host` uses (rust/sandbox.rs
    // :1389-1392) so the two steps cannot disagree about whether sandboxing is
    // on. On the Windows-only build there is no sandbox runtime, so the gate
    // always resolves to Disabled and spawns stay byte-identical to an
    // unwired build. The mac/linux-only sandbox runtime module was deleted.
    let sandbox_paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    // Keep the load's refusals rather than taking `.settings` alone: this is the
    // document the session actually enforces, and a refused file contributes
    // NOTHING (`config.rs:2871-2876` returns `settings: None` for a document that
    // fails validation), so one typo in any key silently disarms a live `deny`
    // sitting next to it. r58-secfix closed the same hole on the `permissions`
    // verb (`commands.rs:3974` `effective_policy_settings`) and named this site as
    // its session-path twin (`.loop/r58-lanes/SECFIX-NEXT-SITE.md` §1).
    let config::SettingsWithErrors {
        settings: sandbox_merged,
        errors: sandbox_refusals,
    } = config::load_settings_with_errors(
        &sandbox_paths,
        &config::enabled_setting_sources(),
        &config::local_policy_sources(&sandbox_paths),
        // The plugin settings base is a real settings layer: a plugin that
        // declares `settings.agent` must be visible to every consumer of the
        // cascade, which is why this is not `None` any more.
        plugins::plugin_settings_base().as_ref(),
    );
    let persist_session = !options.no_session_persistence
        && !config::session_persistence_disabled_by_cleanup_period(&sandbox_merged);
    if !persist_session {
        validation::validate_without_session_store(&options)?;
    }
    let sandbox_detected = commands::SandboxHost::detect();
    tools::shell_tools::install_sandbox_session(
        &sandbox::SettingsView::new(sandbox_merged.clone()),
        &sandbox::SandboxStartupHost {
            platform: sandbox_detected.platform,
            supported_platform: sandbox_detected.supported_platform,
            dependency_check: sandbox_detected.dependency_check,
        },
    );
    // One resolution feeds every mode consumer below — legacy resolves once
    // (main.tsx:1398) and threads the result; the four open-coded matches this
    // replaces had already drifted (two differed in arm order, one bailed on
    // auto, none saw the DSP flags).
    let mut resolved_mode = resolve_permission_mode(&options, &sandbox_merged, false)?;
    if let Some(notification) = resolved_mode.notification.as_deref() {
        // Legacy queues this into the REPL's initial notification list
        // (main.tsx:2888-2894, priority 'high'). The Rust TUI has no
        // notification queue yet, so stderr carries it — visible, not a
        // second stdout protocol surface. DIVERGENCE recorded in
        // docs/rust-rewrite/COMPATIBILITY.md's wake.
        eprintln!("codeness: {notification}");
    }
    // Claude in Chrome, legacy's startup hook (`main.tsx:1531-1583`). It runs
    // after permission-mode resolution and before the trust dialog, the same
    // relative point as legacy; `--mcp-config` is parsed later (inside
    // `ToolRegistry::discover`), so only the entry merge moves with it.
    let chrome_startup = resolve_chrome_startup(
        &mut options,
        resolved_mode.mode == permissions::PermissionMode::BypassPermissions,
    )?;
    // WORKSPACE TRUST, resolved BEFORE the registry opens. This position is the
    // gate for every subsystem `ToolRegistry::open` starts: it connects every
    // startup MCP server (`mcp::connect_startup_servers_with_ide`), spawning
    // stdio children and running project/local `headersHelper` commands, and it
    // folds the settings hooks into `registry.hooks`. Legacy does the same work
    // only after the dialog: `showSetupScreens` at `src/main.tsx:2247`
    // precedes `prefetchAllMcpResources` at `:2417` ("Prefetch MCP resources
    // after trust dialog (this is where execution happens)"). Opening the
    // registry first would let a repository the user has not trusted spawn
    // processes before the prompt.
    //
    // The predicate is exactly the set of flows that used to reach the
    // post-dialog block: `--print` and piped stream input return above.
    // `resolve_workspace_trust` answers every other headless shape
    // (`!stdout.is_terminal()`) `Skipped(NonInteractive)` without a dialog or a
    // write, so a tty-stdin run with a piped stdout still resolves here exactly
    // as before, and the later terminal bail remains the user-visible error.
    // Resolve the provider/model snapshot only after the trusted environment is
    // installed, and before ToolRegistry::open starts MCP reader threads. This
    // avoids capturing a pre-trust route for the first foreground request.
    // Headless startup has already applied its full environment in stage 2a;
    // demo mode keeps its existing no-apply rule.
    let (trust, (mut settings, model_catalog)) = startup_settings::resolve_after_trust(
        interactive_flow,
        resolve_workspace_trust_at_startup,
        post_dialog_env_should_apply,
        || apply_full_settings_env(&options, &startup_environment),
        || Settings::load_for_session(&options, interactive_flow),
    )?;
    // The `headersHelper` trust verdict, resolved BEFORE the registry opens so
    // project/local helpers see the same answer legacy's
    // `getMcpHeadersFromHelper` would: compatible headless skips the check, an
    // accepted dialog (including the home-directory, session-only case) allows
    // it, and strict automation without explicit trust refuses the command.
    // `trust_gate_for_outcome` is reused rather than re-deriving the predicate
    // so the helper gate and the hook gate cannot disagree about `IS_DEMO` /
    // `CLUBBIT`.
    let headers_helper = if !startup_policy.mcp_headers_helper.is_approved() {
        mcp::HeadersHelperContext::untrusted()
    } else if session_is_non_interactive(&options, io::stdout().is_terminal()) {
        mcp::HeadersHelperContext::non_interactive()
    } else if trust.is_some_and(|outcome| {
        trust_gate_for_outcome(&outcome, persisted_trust_for_cwd) == TrustGate::Allowed
    }) {
        mcp::HeadersHelperContext::trusted()
    } else {
        mcp::HeadersHelperContext::untrusted()
    };
    let mut registry = ToolRegistry::open_with_policy(
        &options,
        &shutdown,
        &plugin_dirs,
        headers_helper,
        chrome_startup.as_ref().map(|startup| startup.entry.clone()),
        automation_mode,
        startup_policy.executable_extensions,
        !startup_policy.trusted_settings_only,
    )?;
    let chrome_allowed_tools = chrome_startup
        .as_ref()
        .map(|startup| startup.allowed_tools.clone())
        .unwrap_or_default();
    registry.startup_prompt_append = chrome_startup.map(|startup| startup.prompt_append);
    // Legacy's foreground shell sink is the session's task directory
    // (`getTaskOutputPath` -> `getTaskOutputDir`, `diskOutput.ts:49-74`), not
    // the `tool-results/` directory that receives the model-facing copy. Bind
    // the live tasks directory once; a foreground Bash/PowerShell call writes
    // `<tasks>/<task id>.output` and removes it after the copy, exactly where
    // legacy's file mode puts it.
    if !persist_session {
        bind_private_agent_files(&mut registry, api::process_session_id())?;
    }
    if let Ok(tasks) = registry.local.background_tasks() {
        tools::shell_tools::install_task_output_dir(Some(tasks.tasks_dir().to_path_buf()));
    }
    // The hook trust gate, evaluated at the first position a hook can run:
    // `run_session_start_hook` sits ~119 lines below and the registry above has
    // already folded the project-scoped settings hooks into `registry.hooks`.
    // The dialog has now been answered, so the persisted lookup covers an
    // accepted non-home directory. The home-directory case is deliberately
    // still `Deferred`: its acceptance is session-only (`TrustDialog.tsx:174-178`)
    // and this port persists no session trust, so the post-dialog block below
    // flips the gate and re-fires exactly that one hook.
    // Strict untrusted sessions keep trusted settings and explicit hooks while the
    // shared executor rejects project and extension definitions on every call path.
    let hook_execution_policy = startup_policy
        .load_project_hooks(hooks::HookExecutionPolicy::compatible)
        .unwrap_or_else(hooks::HookExecutionPolicy::trusted_only);
    registry.hooks.set_execution_policy(hook_execution_policy);
    registry
        .instruction_hooks
        .set_execution_policy(hook_execution_policy);
    registry
        .plugin_hook_base
        .set_execution_policy(hook_execution_policy);
    registry.trust_gate = trust_gate_before_dialog(
        &options,
        io::stdout().is_terminal(),
        persisted_trust_for_cwd,
    );
    let mut permissions = tool_permissions(
        &options,
        &registry,
        resolved_mode.mode,
        &chrome_allowed_tools,
    )?;
    registry
        .local
        .set_agent_swarms_enabled(tools::swarms_enabled_from_env());
    registry
        .local
        .set_team_identity(tools::TeamIdentity::from_env());
    registry.local.plan_state_mut().set_mode(resolved_mode.mode);
    // CCR upstreamproxy (`src/entrypoints/init.ts:161-182`): start the local
    // CONNECT relay so agent subprocesses can reach org-configured upstreams
    // with credential injection. Legacy gates the *call* on
    // `isEnvTruthy(CLAUDE_CODE_REMOTE)` and re-checks the same marker plus
    // `CCR_UPSTREAM_PROXY_ENABLED` inside `initUpstreamProxy`
    // (`upstreamproxy.ts:85-94`); `upstream_proxy::proxy_gate` contains both
    // checks, so the outer gate here is only what keeps a non-CCR startup from
    // touching the filesystem. Fail open on every path: the module logs the
    // reason and returns a disabled state, exactly like legacy's `try`/`catch`
    // at `:177-181` ("continuing without proxy").
    //
    // The result is discarded because the state is process-global
    // (`upstream_proxy::state()` / `get_upstream_proxy_env()`), which is how
    // legacy's module-level `state` (`upstreamproxy.ts:71`) behaves.
    if config::env_truthy("CLAUDE_CODE_REMOTE") {
        let _ = upstream_proxy::init_upstream_proxy();
    }
    // `fresh_worktree.clone()`: the `--no-session-persistence` shape keeps no
    // session to read the record back from, but legacy's record is process
    // state and exists there too (`createWorktreeForSession`,
    // `src/utils/worktree.ts:708-775`).
    // `void lockCurrentVersion()` (`src/setup.ts:303` -> `installer.ts:1048`):
    // session start claims the running version so a concurrent update or the
    // retention sweep cannot delete this binary under the session. Legacy
    // registers the release on `process.on('exit')`; the guard's `Drop` is the
    // port's equivalent (see [`RunningVersionLock`]). Declared here, the last
    // step before the session exists, so the fast paths above (`--version`,
    // daemon workers, the `update` verb) never take it — legacy's `setup()` is
    // not on those paths either.
    let _running_version_lock = RunningVersionLock::acquire();
    let mut session_state =
        SessionState::open(&options, &settings, fresh_worktree.clone(), persist_session)?;
    // Restore the generating configuration (`--model`/`--effort`/`--thinking`)
    // a resumed session last ran with BEFORE the client and `ModelRuntime` are
    // built below; an explicit resuming flag still wins. See
    // [`apply_resumed_runtime_configuration`] for the precedence rule.
    apply_resumed_runtime_configuration(&mut options, session_state.session.as_ref());
    // A restored model must count as "configured" for the `model_was_missing`
    // gate below, which otherwise reports an empty model and applies that empty
    // string to the client, clobbering the value just restored. `settings` was
    // resolved above, before the session opened, so it cannot know the saved
    // model yet; mirror it here exactly when the config supplied none. When the
    // config DID name a model, `settings.model` stays put and the restored
    // `options.model` still wins inside `ModelRuntime`'s selection ladder.
    if settings.model.is_empty()
        && let Some(model) = options.model.clone()
    {
        settings.model = model;
    }
    let mut roster =
        agents::load_agents_with_plugins(&agents::default_setting_sources(), &plugin_dirs).all;
    if let Some(raw) = &options.agents_json {
        match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) if value.is_object() => roster.extend(agents::parse_agents_json(
                &serde_json::json!({"agents":value}),
                agents::AgentSource::Flag,
            )?),
            _ => eprintln!("codeness: ignored invalid --agents JSON object"),
        }
    }
    let active_agents = agents::active_agents(&roster);
    let agent_selection = resolve_main_thread_agent(
        options
            .agent
            .as_deref()
            .or_else(|| sandbox_merged["agent"].as_str()),
        options.model.as_deref(),
        session_state
            .session
            .as_ref()
            .and_then(|session| session.metadata.agent_setting.as_deref()),
        &active_agents,
    );
    let model_was_missing = settings.model.is_empty();
    if model_was_missing {
        let snapshot = model_tiers::AgentModelRoutes::catalog_settings(
            &sandbox_merged,
            &settings,
            &model_catalog,
        );
        // Interactive startup must not abort on an unresolved model: the TUI
        // opens with an empty model and the user configures one with `/model`
        // or `/provider`. `Settings::load_for_session(interactive=true)` already
        // defers its own selection, so this mirrors that tolerance. A headless
        // run keeps the fatal error.
        let resolved = model_tiers::AgentModelRoutes::from_settings(&snapshot, &settings)
            .without_parent(
                agent_selection.model_tier,
                agent_selection.model_override.as_deref(),
                &settings,
            );
        match resolved {
            Ok(model) => settings.model = model,
            Err(error) if interactive_flow => {
                eprintln!(
                    "codeness: no model configured for this provider; set one with /model or /provider. ({error})"
                );
            }
            Err(error) => return Err(error),
        }
    }
    let mut client = match settings.provider {
        Some(kind) => ApiClient::new_for_provider(settings.clone(), kind)?,
        None => ApiClient::new(settings.clone())?,
    }
    .with_fast_mode(Some(persisted_fast_mode));
    // Learn the deployment's published window before anything reads it. The
    // footer, the context panel and the auto-compact threshold all resolve the
    // window from the catalogue when they are built, so a gateway model that
    // published 1M would otherwise spend the whole session believing it has
    // 200k. Cheap: one cached file, or one 2-second `/models` probe on a custom
    // endpoint only. A first launch with no credential must not spend that
    // window probing an endpoint it cannot authenticate to.
    // Headless one-shot runs must not spend a request on a discovery probe
    // before their prompt, and mock-provider fixtures expect the first socket
    // to be the POST. Interactive sessions still need the real window for the
    // footer and auto-compact before the first turn.
    if interactive_flow {
        warm_startup_deployment_limits(&client);
    }
    // Use the client's guarded default refresher: borrowed subscription OAuth
    // must never be refreshed or replayed against a custom endpoint. The helper
    // still targets the writable state home rather than a `--settings` path.
    client.enable_oauth_refresh();
    if interactive_flow && session_state.locator.is_some() {
        let db_path = sandbox_paths.codeness_home.join("command_history.db");
        registry.command_history = command_history::CommandHistory::open(db_path)
            .ok()
            .map(Arc::new);
    }
    // The flag disables the resumable transcript, NOT legacy's independent
    // process-liveness registry (`main.tsx:2532-2548`). Keep the guard in this
    // stack frame so normal return and every subsequent error remove the file;
    // best-effort registration failure must not abort a headless invocation.
    let _concurrent_session = if options.no_session_persistence {
        config::codeness_home().and_then(|home| {
            ConcurrentSessionRegistration::register(&home, &api::process_session_id())
        })
    } else {
        None
    };
    // The worktree restore inside `SessionState::open` may have chdir'd, but
    // `ToolRegistry::open` rooted the tool workspace earlier, in the launch
    // directory. Move it with the process (`sessionRestore.ts:352-359`):
    // otherwise a resumed session reads and writes from the wrong tree while
    // its process cwd and saved metadata claim the worktree.
    if let Ok(cwd) = std::env::current_dir() {
        registry.hooks.set_session_cwd(cwd.clone());
        registry.local.workspace_mut().switch_root(&cwd)?;
    }
    // The tool-level worktree record, which only `EnterWorktree` ever set — so a
    // `--worktree` session reached `ExitWorktree` with no record and got its
    // no-op refusal even though it was demonstrably inside one.
    // Legacy sets this value twice: at creation (`createWorktreeForSession`
    // assigns `currentWorktreeSession`, `src/utils/worktree.ts:708-775`) and on
    // resume (`restoreWorktreeSession`, `src/utils/sessionRestore.ts:359`). The
    // session record now holds the same value (`WorktreeResume::Fresh` /
    // `Restored`), and `--fork-session` cannot reach here with one (`Session::fork`
    // clears both fields). The `fresh_worktree` fallback covers
    // `--no-session-persistence`, where no session exists to read it back from.
    let seeded_worktree = session_state
        .session
        .as_ref()
        .and_then(|session| {
            session::PersistedWorktreeSession::from_transcript_value(
                session.metadata.worktree_state.as_ref(),
            )
        })
        .or(fresh_worktree);
    if let Some(record) = seeded_worktree {
        registry
            .local
            .set_worktree_session(tools::WorktreeSession::from_persisted(&record));
    }
    // `--rewind-to` restores the mode recorded for the boundary it truncates
    // to (`Session::rewind_to` mirrors legacy `rewindConversationTo`,
    // `src/screens/REPL.tsx:3721-3728`). A plain resume does NOT restore the
    // saved mode: legacy's `processResumedConversation` never touches
    // `toolPermissionContext`, so the CLI/settings resolution stays in charge
    // unless the user asked to rewind.
    if options.rewind_to.is_some()
        && let Some(mode) = session_state
            .session
            .as_ref()
            .and_then(|session| session.metadata.permission_mode.as_deref())
            .and_then(permissions::PermissionMode::parse)
    {
        let mode = if mode == permissions::PermissionMode::BypassPermissions
            && !resolved_mode.bypass_available
        {
            resolved_mode.mode
        } else {
            mode
        };
        resolved_mode.mode = mode;
        registry.local.plan_state_mut().set_mode(mode);
    }
    // THE PLAN STATE IS INSTALLED OUTSIDE THE `Some(session)` BLOCK, on purpose.
    //
    // Both of these used to sit inside it, and that made them reachable only for
    // the shape that PERSISTS a transcript. `SessionState::open` answers
    // `session: None` for `--no-session-persistence` (`:10531-10536`), so on that
    // shape both fields kept `PlanModeState::new`'s defaults: `plan_slug: None`,
    // therefore `plan_file_path()` (`permissions.rs:4270-4274`) answered `None`,
    // therefore `ask_rich`'s `if let Some(path)` left
    // `turn_state.plan_file_path` at `PromptTurnState::default()`'s `""`. The
    // reminder then rendered a sentence with no path in it at all:
    //
    //   No plan file exists yet. You should create your plan at  using the Write tool.
    //
    // Measured on the real binary before this change; `tests/planmode_lane_r82.rs`
    // is the black-box proof (`plan_mode_reminder_names_a_real_plan_file_without_session_persistence`).
    //
    // Legacy has no such hole, and that is the evidence for moving these rather
    // than documenting the difference: `getPlanSlug()`
    // (`src/utils/plans.ts:32-49`) takes `sessionId ?? getSessionId()` and
    // GENERATES a slug lazily if the cache misses, so it never needs a persisted
    // session; `getPlansDirectory()` (`:79-111`) is memoized but otherwise
    // unconditional. `api::process_session_id()` is this port's `getSessionId()`:
    // a lazily minted process id that exists independently of persistence
    // (`state.ts:331`, mirrored in `api.rs:4296-4306`), and `SessionState::open`
    // has already bound it to the real session id when there is one
    // (`:10632-10634`). So the persisted shape keeps naming exactly the file it
    // named before — this only fills in the shape that had nothing.
    //
    // Plan files live under the Rust config directory and are named after the
    // session, so `/plan` output survives the process instead of landing in a
    // per-process temp directory. A `plansDirectory` setting is honored through
    // `plans::plans_directory` — including legacy's "must stay in the project"
    // traversal guard — instead of being silently ignored.
    // Plan files are durable state under the codeness home, never beside a
    // `--settings` document. The `plansDirectory` setting can still relocate
    // them, but the default root must not follow the document.
    let plans_directory = plans::plans_directory(
        &settings.state_dir,
        &sandbox_paths.cwd,
        sandbox_merged
            .get("plansDirectory")
            .and_then(serde_json::Value::as_str),
    );
    registry
        .local
        .plan_state_mut()
        .set_plans_directory(plans_directory.clone());
    // `copyPlanForResume` / `copyPlanForFork` (`plans.ts:164-264`). A resumed
    // transcript carries `slug` on its entries (legacy `getSlugFromLog`), so the
    // resumed session reuses the plan file it was writing before. A fork instead
    // copies that file to the fork's own slug, or the two sessions would
    // clobber each other. Fresh sessions keep the session-id slug the r81/r82
    // fixtures pin.
    let remote_environment = plans::is_remote_environment(
        std::env::var("CLAUDE_CODE_ENVIRONMENT_KIND")
            .ok()
            .as_deref(),
    );
    // Legacy `getPlanSlug()` generates a word slug for every fresh session
    // (`plans.ts:37-55`); only a resumed transcript reuses its recorded slug.
    // The r81/r82 fixtures pin the path SHAPE (`<plans dir>/<slug>.md`), not
    // the slug value, so the session id is no longer a stand-in for a slug.
    let plan_slug = match session_state.session.as_ref() {
        Some(session) if options.fork_session => {
            plan_file::plan_for_fork(
                &plans_directory,
                session.metadata.plan_slug.as_deref(),
                &session.transcript,
                &mut words::SystemRng,
            )
            .slug
        }
        Some(session) => {
            plan_file::resolve_plan_for_session(
                &plans_directory,
                session.metadata.plan_slug.as_deref(),
                &session.transcript,
                remote_environment,
                &mut words::SystemRng,
            )
            .slug
        }
        None => plans::unique_plan_slug(&plans_directory, &mut words::SystemRng),
    };
    registry
        .local
        .plan_state_mut()
        .set_plan_slug(Some(plan_slug.clone()));
    if let Some(session) = session_state.session.as_mut() {
        if session.metadata.plan_slug.as_deref() != Some(plan_slug.as_str()) {
            session.metadata.plan_slug = Some(plan_slug.clone());
            session_state.save()?;
        }
    }
    // `persistFileSnapshotIfRemote` (`plans.ts:360-397`): the remote-only
    // transcript WRITER. A CCR session's local plan file does not survive pod
    // recycling, so the plan is appended as a `file_snapshot` system entry
    // that `plans::plan_for_resume` can recover. Local sessions return without
    // writing — their plan file persists.
    //
    // Legacy calls this fire-and-forget from `normalizeToolInput` before the
    // ExitPlanMode permission decision and again after an edited plan is
    // written (`ExitPlanModeV2Tool.ts:256-261`, `src/utils/api.ts:578`). The
    // edited-plan call site is now wired in `tools::plan_mode::exit`, which
    // queues via `plans::persist_file_snapshot_if_remote`; the host drains the
    // queue in `SessionState::update_with_provider` (the write half). The
    // pre-permission `normalizeToolInput` call site remains a named edge.
    if let Some(session_id) = session_state
        .session
        .as_ref()
        .map(|session| session.id.clone())
    {
        // File-history snapshots are durable state under the codeness home; a
        // `--settings` document root must not host `file-history/`.
        install_file_history(
            &mut registry,
            &session_state,
            &settings.state_dir,
            session_is_non_interactive(&options, io::stdout().is_terminal()),
        );
        client.set_session_id(session_id.clone());
        // Skill expansion substitutes `${CLAUDE_SESSION_ID}`; without this it
        // would stay literal in every expanded skill prompt.
        registry
            .local
            .skill_sources_mut()
            .set_session_id(Some(session_id.clone()));
        // The task table is keyed by session; without this TaskCreate and
        // friends fall back to a shared `tasklist` file, so concurrent sessions
        // would see each other's tasks.
        registry.local.set_session_id(session_id.clone());
    }
    // `/btw`'s remote leg. Both slash dispatch sites (the TUI's
    // `dispatch_for` at `tty.rs:212` and the print/initial-prompt sites below)
    // read the module-wide `SIDE_QUESTION_RUNNER` slot, so installing once here
    // covers the reachable command. A client that cannot be rebuilt (no
    // credential, unsupported provider) leaves the slot empty and `/btw` keeps
    // its honest "no runner is wired" refusal instead of faking an answer.
    let _ = commands::install_api_side_question_runner(&client);
    // Install the MCP counter only after the client and the session's output root exist.
    {
        let directory = match &registry.private_agent_files {
            Some((_, files)) => Some(files.path().join(mcp::TOOL_RESULTS_SUBDIR)),
            None => tool_result_budget_dir(),
        };
        // An OWNED second client, not the run's `&mut client`: the seam is
        // `Arc<dyn Fn + Send + Sync>` inside a `Mutex<McpRegistry>`, so it needs
        // `'static`, and `ApiClient` is not `Clone`. Rebuilding from
        // `settings_snapshot()` is the in-repo precedent (`install_child_runner`,
        // `:1009`, and `api::subagent_runner::client_factory` at `:1030`).
        // One small aux client per purpose, one intent per client. The
        // counter is a token-counting seam, not the turn loop, so it stays
        // `None` (the `with_fast_mode` default); the `run()` client above
        // and every child factory below carry `Some(persisted_fast_mode)`.
        if let (Some(directory), Ok(counter_client)) = (
            directory,
            api::ApiClient::new_for_provider(client.settings_snapshot(), client.provider()),
        ) {
            let large =
                mcp::McpLargeOutput::in_directory(directory, move |content: &serde_json::Value| {
                    // `countMessagesTokensWithAPI(messages, [])`
                    // (`mcpValidation.ts:165-172`) -- one `user` message whose
                    // `content` IS the MCP result (a string or a block array,
                    // whichever legacy got), and an empty tools array.
                    counter_client.count_messages_tokens_with_api(
                        &[serde_json::json!({"role": "user", "content": content})],
                        &[],
                    )
                });
            if let Ok(mut registry) = registry.mcp.lock() {
                registry.set_large_output(Some(large));
            }
        }
    }
    // Plugin skills are discovered from each plugin's own `skills` root.
    for dir in &plugin_dirs {
        registry
            .local
            .skill_sources_mut()
            .add_plugin_dir(dir.join("skills"));
    }
    // Registering the bundled skills is idempotent and must happen before any
    // `/skills` listing or `Skill` invocation reads the registry.
    skills::init_bundled_skills();
    registry.local.set_agent_roster(active_agents.clone());
    // ToolRegistry::open builds definitions before `--agents` is merged. Refresh
    // the already-built Agent description with the same live roster used for
    // dispatch, so custom rows are advertised on the wire (tool-001).
    let prompt_roster = tools::agent_prompt_roster(&active_agents, &[], None, &[]);
    if let Some(agent) = registry
        .definitions
        .iter_mut()
        .find(|definition| definition.name == tools::AGENT_TOOL_NAME)
    {
        tools::set_agent_tool_roster(agent, &prompt_roster);
    }
    // Apply the selected agent exactly where legacy does: persist
    // `agent-setting` for the next resume, take the custom agent's prompt for
    // non-interactive runs, and let its model fill the empty model slot (the
    // client swap happens after `ModelRuntime::reconcile_client` below, because
    // that pass can rebuild the client).
    if let Some(agent_type) = agent_selection.agent_type.as_ref()
        && let Some(current) = session_state.session.as_mut()
    {
        current.metadata.agent_setting = Some(agent_type.clone());
    }
    if let Some(prompt) = &agent_selection.system_prompt
        && options.system_prompt.is_none()
        && options.append_system_prompt.is_none()
        && session_is_non_interactive(&options, io::stdout().is_terminal())
    {
        options.system_prompt = Some(prompt.clone());
    }
    if options.effort.is_none() {
        options.effort = agent_selection.effort.clone();
    }
    // `--thinking enabled` implies high effort, but it is NOT seeded into
    // `options.effort` here: `ModelRuntime::with_catalog` resolves the
    // implied level below a configured `effortLevel`, and an explicit
    // `--effort` (including `none`/`auto`) or `CLAUDE_CODE_EFFORT_LEVEL`
    // outranks both. Seeding it here used to take the explicit-flag branch
    // in that resolution and silently override the settings level.
    let agent_initial_prompt = agent_selection.initial_prompt.clone();
    if agent_selection.agent_type.is_some() {
        session_state.save()?;
    }
    let denied_agent_types = options
        .disallowed_tool_rules()
        .iter()
        .filter_map(|rule| {
            let (name, content) = config::split_permission_rule(rule);
            if tools::canonical_tool_name(&name) == "Agent" {
                content
            } else {
                None
            }
        })
        .collect();
    registry
        .local
        .set_agent_type_rules(None, denied_agent_types);
    registry.local.set_agent_denied_tool_names(
        options
            .disallowed_tool_rules()
            .iter()
            .map(|rule| config::split_permission_rule(rule))
            .map(|(name, _)| tools::canonical_tool_name(&name).to_owned())
            .collect(),
    );
    if let Some(session) = session_state.session.as_ref() {
        registry.local.set_agent_parent_transcript(
            session_transcript_path(&session_state, &session.id).unwrap_or_default(),
        );
    }
    // S1/S3 already wrote the fresh record inside `open`, including
    // `metadata.cwd` (the `WorktreeResume::Fresh` arm of
    // `Session::restore_worktree_for_resume`). Persist it before the first turn
    // so the session file owns the record, as the name-only stamp this
    // replaces did.
    if active_worktree_name.is_some() && session_state.session.is_some() {
        session_state.save()?;
    }
    let mut messages = session_state
        .session
        .as_ref()
        .map(|session| session.messages.clone())
        .unwrap_or_default();
    // The teleported transcript replaces whatever local history existed. A
    // `--no-session-persistence` run still gets the local `messages` copy;
    // a persisted one also owns it in the session file, so the next
    // `--resume` sees the same conversation.
    if let Some(resume) = teleport_resume.take() {
        log_debug(&format!(
            "[teleport] resumed session {} on branch '{}'",
            resume.session_id, resume.result.branch_name
        ));
        if let Some(error) = &resume.result.branch_error {
            log_debug(&format!(
                "[teleport] branch checkout failed: {}",
                error.message
            ));
        }
        messages = resume.result.messages.clone();
        if let Some(session) = session_state.session.as_mut() {
            session.messages = resume.result.messages;
            session.rich_history = resume.result.rich_history;
        }
        if session_state.session.is_some() {
            session_state.save()?;
        }
    }
    if let Some(session) = &session_state.session {
        let restored = if registry.rich {
            session.replay_history_for_provider(settings.api_format)
        } else {
            Ok(session::reconcile_rich_history(
                &messages,
                &session.rich_history,
            ))
        };
        registry.history = match restored {
            Ok(history) => history,
            Err(error) => {
                // The exit path owns the same cleanup registry legacy does
                // (`entrypoints/init.ts:189`): language servers say goodbye
                // through the protocol, and a failure is logged only.
                if let Err(error) = registry
                    .local
                    .shutdown_lsp_pool(tools::lsp_tool::DEFAULT_SHUTDOWN_DEADLINE)
                {
                    eprintln!("codeness: LSP server shutdown failed: {error:#}");
                }
                let cleanup = registry.close_mcp();
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cleanup) => anyhow::anyhow!("{error:#}; MCP shutdown failed: {cleanup:#}"),
                });
            }
        };
    }
    // Persisted system messages are replaced, not prepended, on resume.
    let mut models = model_runtime::ModelRuntime::with_catalog(
        &options,
        &client.settings_snapshot(),
        sandbox_paths.clone(),
        model_catalog,
    )?;
    if !model_was_missing
        && models.reconcile_client(&options, &mut client)?
        && let Some(session) = session_state.session.as_ref()
    {
        client.set_session_id(session.id.clone());
    }
    let model_settings = models.agent_model_settings(&sandbox_merged, &client.settings_snapshot());
    if model_was_missing {
        models.apply_agent_model(&mut client, settings.model.clone())?;
    } else if agent_selection.model_tier.is_some() || agent_selection.model_override.is_some() {
        let model = api::subagent_runner::resolve_main_agent_model(
            &model_settings,
            &client,
            agent_selection.model_tier,
            agent_selection.model_override.as_deref(),
        )?;
        models.apply_agent_model(&mut client, model)?;
    }
    // Agent/tier reconciliation above can replace the startup model after the
    // earlier warm call. Re-read the FINAL model's deployment facts before the
    // prompt, context panel, footer, and compact threshold are built.
    if interactive_flow {
        warm_startup_deployment_limits(&client);
    }
    if model_was_missing {
        models.configure_fallback(&options, &mut client)?;
    }
    registry.fallback_policy = models.fallback_policy(&options);
    registry.effort = models.request_effort();
    // Seed an explicit `--effort auto` (or a resumed `auto`, already applied
    // onto `options`) into the session metadata so the first save keeps the
    // auto intent instead of collapsing it to unset; the save-side
    // `persisted_effort_level` then carries it forward stickily.
    if options.effort.as_deref().and_then(cli_args::cli_effort_level) == Some("auto")
        && let Some(session) = session_state.session.as_mut()
    {
        session.metadata.effort_level = Some("auto".to_owned());
    }
    // The resumed session's saved thinking mode/budget was seeded onto
    // `options` by `apply_resumed_runtime_configuration`; the registry was
    // built before the session existed, so re-derive it here with the same
    // `session_thinking` resolver the startup path uses. With no restored
    // values this yields the identical settings/env answer it did at
    // construction, so a fresh session is unchanged.
    if let Some(session) = session_state.session.as_ref()
        && (session.metadata.thinking_mode.is_some()
            || session.metadata.thinking_budget_tokens.is_some())
    {
        let (mode, budget) = session_thinking(&options)?;
        registry.thinking_mode = mode;
        registry.thinking_budget_tokens = budget;
    }
    registry.model_hooks = Some(ApiModelHookRunner::install(
        &mut registry.hooks,
        HookModelEndpoint::new(&client, &model_settings),
    ));
    client.preconnect();
    configure_session_prompt(
        &options,
        &client,
        &mut registry,
        &mut messages,
        session_state.session.as_mut(),
        &plugin_dirs,
        &api::CancellationToken::from_shutdown(&shutdown.cancellation_token()),
    )?;
    let mut writer = OutputWriter::new(&options)
        .with_run_clock(std::time::Instant::now())
        .with_run_stats(output::RunStats {
            session_id: Some(session_state.runtime_id()),
            ..Default::default()
        });
    let prompt = options.prompt_text();
    let mut prompt = if prompt.trim().is_empty() && !stdin_data.is_empty() {
        stdin_data.clone()
    } else {
        prompt
    };
    // Legacy prepends the agent's `initialPrompt` before the user's text
    // (`src/main.tsx:2103-2108`), so a slash command in it is processed first.
    if let Some(initial) = agent_initial_prompt.as_deref() {
        prompt = if prompt.trim().is_empty() {
            initial.to_owned()
        } else {
            format!("{initial}\n\n{prompt}")
        };
    }
    let lifecycle_cancel = api::CancellationToken::new();
    // CLAUDE_ENV_FILE paths are session-scoped (`sessionEnvironment.ts:15-31`);
    // hooks read it back per event when they run.
    if let Some(id) = session_state
        .session
        .as_ref()
        .map(|session| session.id.clone())
    {
        registry.hooks.set_session_id(id);
    }
    registry
        .local
        .set_agent_hooks(Arc::new(registry.hooks.clone()));
    emit_loaded_instructions(&mut registry, &session_state, &lifecycle_cancel)?;
    run_session_start_hook(&registry, &session_state, &lifecycle_cancel)?;

    // Legacy yields system/init as the FIRST stream message of every query
    // (src/QueryEngine.ts:540-551) but AFTER that turn's input is parsed
    // (:416 processUserInput runs first): a run whose input fails to parse
    // never sprouts an init line, and interactive REPL mode emits none at
    // all (its Remote-Control bridge sends it on connect,
    // src/hooks/useReplBridge.tsx:297). So the payload is assembled here
    // from the live registries - output.rs is a pure formatter that reads
    // nothing - and emitted at each mode's post-parse point: print mode
    // under read_prompt, stream-input mode once per accepted line. Text and
    // json output sprout no init (write_system_init is format-gated
    // internally, and the interactive branch is excluded by construction).
    let init_wanted = options.output_format == OutputFormat::StreamJson
        && (options.print
            || (options.input_format == InputFormat::StreamJson && !io::stdin().is_terminal()));
    let init_facts = if init_wanted {
        Some(SystemInitFacts::collect(
            &options,
            &registry,
            &client,
            &session_state,
            &plugin_dirs,
            &settings,
            &sandbox_paths,
            &sandbox_merged,
            &active_agents,
            &models,
            &permissions,
        )?)
    } else {
        None
    };

    // Both child completions and busy TUI submissions wake the same turn queue.
    // Bind the runner only after the parent model, effort and hooks are final.
    let queue = TurnQueue::new();
    bind_queue_audit(&queue, &session_state);
    install_child_runner(
        &mut registry,
        &client,
        &permissions,
        &session_state,
        &shutdown,
        &queue,
        &models,
    )?;
    // Install the per-dispatch slash facts the loop owns. `SlashRuntime` is a
    // thread-local on purpose (a test redirects one config home per dispatch),
    // so the install and every later slash read happen on THIS thread: the
    // print-mode dispatches below, the interactive initial-prompt dispatch,
    // and `tty::run_with_plugins_and_models` (single-threaded event loop) all
    // run here. The Chrome fields mirror `setChromeFlagOverride` /
    // `setSessionBypassPermissionsMode` (`main.tsx:1536`, `:1404`); the
    // remaining defaults keep `session_id`/`model` absent and
    // `non_interactive` on its stdin-pipe default, exactly as before this
    // install existed.
    crate::commands::install_slash_runtime(crate::commands::SlashRuntime {
        disable_slash_commands: options.disable_slash_commands,
        chrome_flag: if options.chrome {
            Some(true)
        } else {
            options.no_chrome.then_some(false)
        },
        session_bypass_permissions: resolved_mode.mode
            == permissions::PermissionMode::BypassPermissions,
        ..Default::default()
    });
    let outcome = (|| -> Result<()> {
        // The startup bootstrap cache warm — legacy's `void fetchBootstrapData()`
        // (`src/main.tsx:2359`) inside the prefetch block opened at `:2353`.
        // That block sits at brace depth 0 in legacy's `run()`: the
        // `if (!isNonInteractiveSession)` setup-screen guard closes at `:2312`,
        // the settings-refusal guard closes at `:2342`, and the `--print` branch
        // does not open until `:2591`. So legacy fetches on BOTH the headless and
        // the REPL path, and this call is deliberately not behind `options.print`.
        //
        // Legacy is fire-and-forget (`void`) and this port must be too: the
        // fetch is bounded at 5 s, and running it inline delayed the first TUI
        // frame on every credentialed start even though its only product is a
        // cache the model picker reads back. Spawning keeps the first frame
        // immediate, exactly like the `populate_account_info_at_startup` and
        // settings-sync spawns below.
        //
        // The no-config cold start stays network-free in either shape:
        // `fetch_bootstrap_with` returns `BootstrapSkip::NoCredentials` before
        // sending when there is neither a usable OAuth token nor an API key, so
        // this thread exits at once and never probes the network.
        //
        // A failure is logged and swallowed, which is `fetchBootstrapData`'s own
        // `catch (error) { logError(error) }` (`bootstrap.ts:140-142`): a cache
        // warm must never fail a run.
        //
        // The throttle is `0` — legacy's `getFeatureValue_CACHED_MAY_BE_STALE(
        // 'tengu_cicada_nap_ms', 0)` default. This tree has no GrowthBook client
        // (`api.rs:4637`), so the "never skip on a cold cache" default is the
        // honest value rather than an invented remote one.
        if let Ok(paths) = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())
        {
            let file = paths.legacy_global_config_file();
            let defaults = config::default_global_config();
            let backup_dir = paths.codeness_home.join("backups");
            let bare = options.bare;
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or(0);
            // Legacy's equivalent is `void`-ed and reports through the debug
            // log (`src/utils/telemetry/bootstrap.ts:42-109`), never stderr:
            // writing it to stderr made every `-p` run emit
            // `[Bootstrap] Skipped: no usable OAuth or API key` on a host
            // without credentials, a line legacy never writes.
            let prefetch = std::thread::spawn(move || {
                if let Err(error) = bootstrap_api::run_startup_prefetch(
                    &file,
                    &defaults,
                    &backup_dir,
                    bare,
                    0,
                    now_ms,
                ) {
                    crate::diagnostics::log_for_debugging(
                        &format!("{error}"),
                        crate::diagnostics::DebugLogLevel::Warn,
                    );
                }
            });
            // A detached std::thread does NOT keep the process alive the way a
            // pending Node handle does, so a short `-p` run would exit before
            // the cache write. Headless has no "first frame" to protect, so
            // join there and keep its observable behaviour unchanged. The
            // interactive path stays detached: the REPL outlives the 5 s fetch
            // window, and the user sees the prompt immediately.
            if !interactive_flow {
                let _ = prefetch.join();
            }
        }
        // Legacy's preAction slot: after the managed-settings / policy-limits
        // loads and before the print/REPL split, `void import(
        // './services/settingsSync/index.js').then(m =>
        // m.uploadUserSettingsInBackground())` (`src/main.tsx:966-971`) fires
        // the interactive upload in the background. This port spawns the same
        // fail-open background call only when the direction gate is open;
        // both legacy build literals measure FALSE in this tree, so the
        // default path creates no thread. Interactivity is legacy's
        // `getIsInteractive()` check (`index.ts:66`); the callee also
        // re-checks OAuth eligibility and `--bare`.
        if !session_is_non_interactive(&options, io::stdout().is_terminal())
            && settings_sync::SettingsSyncGates::from_env().upload
        {
            std::thread::spawn(|| settings_sync::upload_user_settings_in_background(true));
        }
        // Legacy's init hook (`src/entrypoints/init.ts:110`) is
        // `void populateOAuthAccountInfoIfNeeded()`: account metadata is
        // filled in when missing, and neither a network failure nor a write
        // failure may fail startup. It runs before the print/REPL split, so
        // both modes get it, and it is spawned because this port's profile
        // fetch is synchronous. `populate_account_info_at_startup` swallows
        // its own errors; the join handle is intentionally dropped.
        std::thread::spawn(crate::auth::populate_account_info_at_startup);
        // Legacy's `void prefetchOfficialMcpUrls()` (`src/main.tsx:418`) sits
        // in `startDeferredPrefetches()`, which runs after first render for the
        // REPL (`interactiveHelpers.tsx:100`) and before `-p` output
        // (`main.tsx:2823`), and early-returns under `--bare` and
        // `CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER`. This port has no deferred
        // prefetch aggregator, so the registry warm rides the same startup
        // block as the other background prefetches; it is fire-and-forget,
        // fail-open, and skipped under both legacy gates.
        if !options.bare && !config::env_truthy("CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER") {
            std::thread::spawn(mcp_registry::prefetch_official_mcp_urls);
        }
        if options.sdk_url_enabled() {
            let url = options.sdk_url.clone().unwrap_or_default();
            return run_sdk_remote(
                &mut client,
                &mut messages,
                &mut session_state,
                &mut writer,
                &mut registry,
                &permissions,
                &shutdown,
                &queue,
                init_facts.as_ref(),
                options.replay_user_messages,
                &url,
                options.debug_enabled(),
            );
        }
        if options.print {
            // `-p --input-format stream-json` with no positional prompt is the
            // SDK shape: stdin is a stream of frames, not one JSON object.
            // Legacy feeds every frame through the same Query loop
            // (`print.ts:2816`), so reuse the multi-frame reader instead of
            // `read_prompt`'s whole-stdin `from_str`, which rejected the
            // second frame (`main.rs` `must contain a JSON object`).
            if options.input_format == InputFormat::StreamJson
                && prompt.trim().is_empty()
                && !io::stdin().is_terminal()
            {
                return run_stream_input(
                    &mut client,
                    &mut messages,
                    &mut session_state,
                    &writer,
                    &mut registry,
                    &permissions,
                    &shutdown,
                    options.replay_user_messages,
                    init_facts.as_ref(),
                    &queue,
                );
            }
            let prompt = match read_prompt(&options, prompt, &shutdown) {
                Ok(prompt) => prompt,
                Err(error) => {
                    if options.output_format == OutputFormat::StreamJson {
                        return Err(write_failure_preserving_root(&writer, error));
                    }
                    return Err(error);
                }
            };
            // Print mode enters Query exactly once, so init rides before the
            // first output message here. A failed init write is NOT fatal
            // and does not preempt the provider error: legacy's own init
            // write into a closed pipe cannot throw (Node's
            // process.stdout.write returns false), and this exact scenario
            // is pinned by public_chain_fixture's
            // provider_stream_error_is_primary_when_stdout_is_closed -
            // stdout being closed means no output survives anyway, and the
            // exit status is carried by the primary stream-write failure.
            if let Some(facts) = &init_facts {
                facts.emit(&writer);
            }
            if options.input_format != InputFormat::StreamJson
                && slash::parse(prompt.trim()).is_some()
            {
                // Legacy's headless print path advertises AND executes only the
                // 15 commands in [`slash::HEADLESS_SLASH_COMMANDS`]; any other
                // command-shaped input takes the unknown-skill path and ends in
                // `result: "Unknown skill: <name>"` with rc 0 (probed
                // 2026-11-24). Gating here, before dispatch, keeps the reduced
                // surface from ever reaching a handler that only exists in the
                // interactive REPL.
                let command_context = command_registry::CommandContext::current();
                if let Some(name) = slash::headless_command_name(prompt.trim()) {
                    if is_disabled_builtin(name, &command_context)
                        || (!slash::headless_allows(name)
                            // These local diagnostic commands have real headless
                            // handlers. The general catalog allowlist controls
                            // advertised skills; it must not preempt their direct
                            // `-p` execution with `Unknown skill`.
                            && !matches!(name, "sandbox" | "doctor" | "permissions"))
                    {
                        return emit_unknown_skill(
                            &writer,
                            &session_state,
                            options.output_format,
                            name,
                        );
                    }
                }
                // Install the runtime the wave slash handlers read
                // (`slash_runtime`): session, model and non-interactive flag
                // come from this run, restored after the dispatch so no
                // later turn inherits them by accident.
                let previous_runtime = commands::install_slash_runtime(commands::SlashRuntime {
                    session_id: session_state
                        .session
                        .as_ref()
                        .map(|session| session.id.clone()),
                    model: options.model.clone(),
                    non_interactive: true,
                    disable_slash_commands: options.disable_slash_commands,
                    config_home_override: None,
                    chrome_flag: if options.chrome {
                        Some(true)
                    } else {
                        options.no_chrome.then_some(false)
                    },
                    session_bypass_permissions: resolved_mode.mode
                        == permissions::PermissionMode::BypassPermissions,
                });
                let action = slash::dispatch_with_plugins(
                    prompt.trim(),
                    session_state
                        .session
                        .as_ref()
                        .map(|session| session.id.as_str()),
                    &plugin_dirs,
                );
                commands::install_slash_runtime(previous_runtime);
                let action = match action {
                    Ok(action) => action,
                    Err(error) => {
                        // The advertised headless surface includes the four
                        // bundled legacy skills this port has no handler for.
                        // Legacy answers them with its unauthenticated-skill
                        // frame (rc 1, empty stderr) rather than losing the
                        // terminal event, and a headless consumer needs one.
                        let bundled = slash::headless_command_name(prompt.trim())
                            .is_some_and(|name| output::HEADLESS_BUNDLED_SKILLS.contains(&name));
                        if bundled {
                            return Err(emit_unauthenticated_skill(
                                &session_state,
                                options.output_format,
                            )?);
                        }
                        return Err(error);
                    }
                };
                if action != slash::Action::NotSlash {
                    return handle_action(
                        action,
                        &mut options,
                        &mut models,
                        &mut client,
                        &mut messages,
                        &mut session_state,
                        &writer,
                        &mut registry,
                        &mut permissions,
                        &shutdown,
                        &plugin_dirs,
                        &queue,
                    );
                }
            }
            // Legacy `print.ts:1169-1192`: the re-enqueued interrupted prompt is
            // drained as the query loop's FIRST turn, so the resumed
            // conversation continues from what the killed turn never answered
            // before the `-p` prompt is sent.
            if let Some(reoffered) = take_pending_resume_prompt() {
                ask_with_cancel(
                    &mut client,
                    &mut messages,
                    &mut session_state,
                    &writer,
                    &mut registry,
                    &permissions,
                    reoffered.trim(),
                    Some(&shutdown),
                    &queue,
                )?;
            }
            // Same gate for `-p`: no credential (legacy recognizes none of this
            // port's generic env key names) means the terminal refusal, exactly
            // as legacy's headless path prints it, and no provider request.
            if !turn_credentials_present(&options, &client) {
                return refuse_turn(&options, &session_state, prompt.trim());
            }
            ask_with_cancel(
                &mut client,
                &mut messages,
                &mut session_state,
                &writer,
                &mut registry,
                &permissions,
                prompt.trim(),
                Some(&shutdown),
                &queue,
            )?;
            return Ok(());
        }
        if options.input_format == InputFormat::StreamJson && !io::stdin().is_terminal() {
            return run_stream_input(
                &mut client,
                &mut messages,
                &mut session_state,
                &writer,
                &mut registry,
                &permissions,
                &shutdown,
                options.replay_user_messages,
                init_facts.as_ref(),
                &queue,
            );
        }
        // The interactive flow is the only path that reaches this block, and it
        // resolved (and, when needed, prompted for) trust before the registry
        // opened. `None` here would mean a headless shape that should have
        // returned above, so failing loudly is better than inventing an answer.
        let trust =
            trust.context("the interactive flow must resolve trust before the registry opens")?;
        // The gate flips to the ANSWERED state for the one case the pre-hook
        // lookup could not see: a home-directory acceptance, which legacy keeps
        // in session memory (`TrustDialog.tsx:174-178`) and this port represents
        // only in `TrustOutcome::Trusted`. Computed ONCE into `after`: two calls
        // would be two config reads and, worse, two chances to disagree.
        //
        // Every other accepted directory was already written before the registry
        // opened, so its pre-hook gate is `Allowed` and this is a no-op; a
        // declined dialog exited in `resolve_workspace_trust_at_startup` before
        // any MCP child or hook existed.
        let after = trust_gate_for_outcome(&trust, persisted_trust_for_cwd);
        let re_fire =
            startup_hook_should_refire(hooks_may_run(registry.trust_gate), hooks_may_run(after));
        registry.trust_gate = after;
        if re_fire {
            run_session_start_hook(&registry, &session_state, &lifecycle_cancel)?;
        }
        // Legacy shows the settings refusals at exactly this point in its own
        // startup — after trust is established, before anything the refusals can
        // disarm gets used (`src/main.tsx:2329-2343`). Warn and continue; see
        // [`report_settings_refusals_for_surface`] for why neither the exit code
        // nor the `-p` stream changes.
        report_settings_refusals_for_surface(
            &sandbox_refusals,
            session_is_non_interactive(&options, io::stdout().is_terminal()),
        );
        if !io::stdin().is_terminal()
            && !headless_no_persistence_allows_piped_stdin(
                options.no_session_persistence,
                io::stdout().is_terminal(),
            )
        {
            bail!("interactive mode needs a terminal; use -p for piped input");
        }
        if options.no_session_persistence
            && options.prompt_text().trim().is_empty()
            && !io::stdout().is_terminal()
        {
            return Err(validation::ValidationError::plain(
                print_io::PrintIoRefusal::MISSING_INPUT
                    .validation_message()
                    .to_string(),
            )
            .into());
        }
        // cli-060: this headless/no-transcript shape follows legacy through its
        // print-input validation, not the interactive terminal setup below.
        if headless_no_persistence_allows_piped_stdin(
            options.no_session_persistence,
            io::stdout().is_terminal(),
        ) {
            return Err(validation::ValidationError::plain(
                print_io::PrintIoRefusal::MISSING_INPUT
                    .validation_message()
                    .to_string(),
            )
            .into());
        }
        // MCP project-server approvals — legacy's
        // `handleMcpjsonServerApprovals` (`src/services/mcpServerApproval.tsx`),
        // reached from `interactiveHelpers.tsx:160` under exactly two guards: an
        // INTERACTIVE run (that file is the interactive helper, so `-p` never
        // reaches it) and `getSettingsWithAllErrors().errors.length === 0`
        // (`:156-160` — a broken settings chain asks nothing). Both are mirrored
        // here, and this sits after the trust dialog because legacy's call does:
        // the mount is inside the post-trust block that starts at
        // `interactiveHelpers.tsx:142` with `setSessionTrustAccepted(true)`.
        //
        // The dialog itself cannot render without a keypress source, so a host
        // whose stdin is a terminal but which cannot be polled gets a refusal
        // from `run()` rather than a hang; that refusal is reported and startup
        // continues, because an unanswered prompt must not block a session that
        // legacy would have let through (legacy's own dialogs are cancellable
        // and `onCancel` is the reject arm, not an abort).
        if sandbox_refusals.is_empty() {
            let cwd = std::env::current_dir()?;
            let approval = mcp::startup_project_mcp_approval(options.settings.as_deref());
            let pending =
                mcp::pending_project_servers(&mcp::project_mcp_config_files(&cwd), &approval);
            match tty::mcp_multiselect_dialog::approval_mount(&pending) {
                tty::mcp_multiselect_dialog::ApprovalMount::Nothing => {}
                tty::mcp_multiselect_dialog::ApprovalMount::Single(server) => {
                    let mut out = io::stdout();
                    match tty::mcp_multiselect_dialog::run_single(&mut out, &server) {
                        Ok(index) => {
                            let choice =
                                tty::mcp_multiselect_dialog::single_approval_choice(&server, index);
                            mcp::record_project_mcp_choice(&cwd, &choice)?;
                        }
                        Err(error) => {
                            eprintln!("codeness: MCP server approval skipped: {error}");
                        }
                    }
                }
                tty::mcp_multiselect_dialog::ApprovalMount::Multi(offered) => {
                    let mut dialog =
                        tty::mcp_multiselect_dialog::McpMultiselectDialog::new(offered.clone());
                    let mut out = io::stdout();
                    match tty::mcp_multiselect_dialog::run(&mut out, &mut dialog) {
                        Ok(choice) => {
                            let answer =
                                tty::mcp_multiselect_dialog::multiselect_choice(&offered, &choice);
                            mcp::record_project_mcp_choice(&cwd, &answer)?;
                        }
                        Err(error) => {
                            eprintln!("codeness: MCP server approval skipped: {error}");
                        }
                    }
                }
            }
        }
        if tty::interactive_terminal_available() {
            writer.set_text_renderer(tty::write_interactive_answer);
            if let Some(session) = &session_state.session {
                tty::restore_transcript(session);
            }
        }
        if !prompt.trim().is_empty() {
            let command_context = command_registry::CommandContext::current();
            let action = if let Some(parsed) = slash::parse(prompt.trim())
                && is_disabled_builtin(parsed.name, &command_context)
            {
                slash::Action::Message(format!("Unknown skill: {}", parsed.name))
            } else {
                slash::dispatch_with_plugins(
                    prompt.trim(),
                    session_state
                        .session
                        .as_ref()
                        .map(|session| session.id.as_str()),
                    &plugin_dirs,
                )?
            };
            let action = if action == slash::Action::NotSlash {
                slash::Action::Prompt(prompt.trim().to_owned())
            } else {
                action
            };
            handle_action(
                action,
                &mut options,
                &mut models,
                &mut client,
                &mut messages,
                &mut session_state,
                &writer,
                &mut registry,
                &mut permissions,
                &shutdown,
                &plugin_dirs,
                &queue,
            )?;
        }
        let session_id = session_state
            .session
            .as_ref()
            .map(|session| session.id.clone());
        // An initial `/plan` runs before the TUI installs its shared controls.
        let mut permission_mode = if permissions.plan_mode() {
            permissions::PermissionMode::Plan
        } else {
            resolved_mode.mode
        };
        let mut live_controls = tty::LiveControls::new(
            permission_mode,
            resolved_mode.bypass_available,
            resolved_mode.interactive_bypass_allowed,
        );
        live_controls.slash_enabled = !options.disable_slash_commands;
        if tty::interactive_terminal_available() {
            permission_mode = live_controls.mode();
            registry.live_controls = Some(live_controls.clone());
            sync_live_permission(&mut registry, &mut permissions, permission_mode);
            install_child_runner(
                &mut registry,
                &client,
                &permissions,
                &session_state,
                &shutdown,
                &queue,
                &models,
            )?;
            refresh_busy_effort(&client, &registry);
        }
        let initial_permission_mode = permission_mode;
        // `--prefill` (`src/main.tsx:1115`): copied out of `options` first
        // because the handler closure below holds `options` mutably for the
        // whole call. The truthiness/trim rules are `tty::prefill_input`'s; this
        // pass-through only carries the raw value to `run_tui`.
        let prefill = options.prefill.clone();
        // REPL bridge decision (`useReplBridge.tsx` → `initReplBridge`): the
        // gate sequence runs against production deps. With the entitlement
        // gate unported this skips at step 1 for every account today; a
        // future eligible outcome is logged and the transport pairing (the
        // `bridge_repl` drivers) is the next lane — the REPL runs either way.
        match auth::config_dir() {
            Ok(config_dir) => {
                let mut deps = bridge_init::ProductionBridgeDeps::new(config_dir);
                let mut rng = || {
                    let mut bytes = [0u8; 4];
                    let _ = getrandom::fill(&mut bytes);
                    u32::from_be_bytes(bytes)
                };
                match bridge_init::init_repl_bridge(
                    &mut deps,
                    &mut rng,
                    bridge_init::InitBridgeOptions::default(),
                ) {
                    bridge_init::InitBridgeOutcome::Skipped(skip) => {
                        if diagnostics::runtime_debug_enabled() {
                            eprintln!(
                                "[bridge:repl] bridge not started ({})",
                                skip.reason.as_str()
                            );
                        }
                    }
                    bridge_init::InitBridgeOutcome::EnvBased(_) => {
                        if diagnostics::runtime_debug_enabled() {
                            eprintln!(
                                "[bridge:repl] bridge eligible (env-based); transport pairing is not wired yet"
                            );
                        }
                    }
                    bridge_init::InitBridgeOutcome::EnvLess(_) => {
                        if diagnostics::runtime_debug_enabled() {
                            eprintln!(
                                "[bridge:repl] bridge eligible (env-less); transport pairing is not wired yet"
                            );
                        }
                    }
                }
            }
            Err(_) => {}
        }
        // The wave slash handlers read the active session/model from the
        // thread-local runtime (`commands::slash_runtime`), and the dispatch
        // runs inside `tty::run_with_plugins_and_models` on this thread. Install
        // it for the whole loop exactly as the print path does above; the
        // handler arms below refresh it when `/model` or a new session changes
        // those facts, and the previous runtime is restored when the loop ends
        // so later dispatches never inherit this session's values.
        let previous_slash_runtime = commands::install_slash_runtime(commands::SlashRuntime {
            session_id: session_id.clone(),
            model: options.model.clone(),
            non_interactive: false,
            disable_slash_commands: options.disable_slash_commands,
            config_home_override: None,
            chrome_flag: if options.chrome {
                Some(true)
            } else {
                options.no_chrome.then_some(false)
            },
            session_bypass_permissions: permission_mode
                == permissions::PermissionMode::BypassPermissions,
        });
        // Hand the session's hook snapshot to the MCP elicitation surface for
        // the lifetime of the interactive loop. Legacy passes the session
        // `AppState` into `registerElicitationHandler`
        // (`src/services/mcp/elicitationHandler.ts:69-72`), so the
        // `Elicitation` / `ElicitationResult` hooks and the
        // `elicitation_response` Notification hook read one snapshot. The TUI
        // mount installs its dialog without hooks (`tty.rs:13424`), and only a
        // session whose trust gate allows hook execution hands one over —
        // the same `shouldSkipHookDueToTrust` rule the tool path applies.
        let _elicitation_hooks = hooks_may_run(registry.trust_gate).then(|| {
            let session_id = session_state
                .session
                .as_ref()
                .map(|session| session.id.clone())
                .unwrap_or_default();
            mcp::install_session_elicitation_hooks(
                registry.hooks.clone(),
                hooks::HookBaseInput::current(session_id),
            )
        });
        let mut display_routes = tui_profile_routes(&sandbox_merged);
        let initial_client = tui_client_identity(&client, &options, &display_routes, &registry);
        mark_onboarding_complete_if_configured(credential_marks_onboarding(
            initial_client.credential,
        ));
        let registry_controls_for_tui = registry.live_controls.clone();
        let interactive = tty::run_with_plugins_and_models(
            |request| match request {
                tty::InteractiveRequest::Action(action) => {
                    let follows_saved_mode = matches!(action, slash::Action::Rewind(_));
                    handle_action(
                        action,
                        &mut options,
                        &mut models,
                        &mut client,
                        &mut messages,
                        &mut session_state,
                        &writer,
                        &mut registry,
                        &mut permissions,
                        &shutdown,
                        &plugin_dirs,
                        &queue,
                    )?;
                    let mut runtime = commands::slash_runtime();
                    runtime.session_id = session_state
                        .session
                        .as_ref()
                        .map(|session| session.id.clone())
                        .or_else(|| session_id.clone());
                    runtime.model = options.model.clone();
                    commands::install_slash_runtime(runtime);
                    if follows_saved_mode {
                        live_controls.set_host_mode(permissions.mode());
                    }
                    permission_mode = live_controls.mode();
                    refresh_busy_effort(&client, &registry);
                    Ok(tty::InteractiveReply::ActionApplied {
                        mode: Some(permission_mode),
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::QueuedPrompt(command) => {
                    let prompt = command.value.extract_text();
                    if !turn_credentials_present(&options, &client) {
                        refuse_turn(&options, &session_state, &prompt)?;
                    } else {
                        ask_with_cancel_and_sdk_permission(
                            &client,
                            &mut messages,
                            &mut session_state,
                            &writer,
                            &mut registry,
                            &permissions,
                            &prompt,
                            Some(&shutdown),
                            &queue,
                            None,
                            None,
                            Some(&command),
                        )?;
                    }
                    refresh_busy_effort(&client, &registry);
                    Ok(tty::InteractiveReply::ActionApplied {
                        mode: Some(live_controls.mode()),
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::ThinkingMode { toggle } => {
                    if toggle {
                        let mode = match registry.thinking_mode.as_deref() {
                            Some("disabled") if registry.thinking_budget_tokens.is_some() => {
                                "enabled"
                            }
                            Some("disabled") => "adaptive",
                            _ => "disabled",
                        };
                        registry.thinking_mode = Some(mode.into());
                        // Re-enabling thinking revokes a remembered level
                        // rejection: `chat_effort`'s own contract is that an
                        // explicit change clears it, and this hotkey path was
                        // the one route that never did, leaving a gateway 400
                        // to downgrade every later request silently.
                        client.clear_effort_rejections();
                    } else {
                        (registry.thinking_mode, registry.thinking_budget_tokens) =
                            session_thinking(&options)?;
                    }
                    refresh_busy_effort(&client, &registry);
                    Ok(tty::InteractiveReply::ActionApplied {
                        mode: None,
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::SetBypass(enabled) => {
                    if !resolved_mode.interactive_bypass_allowed {
                        bail!("/bypass is disabled by policy or for remote sessions");
                    }
                    if !tty::interactive_terminal_available() {
                        bail!("/bypass requires a local interactive terminal");
                    }
                    permission_mode = live_controls.set_bypass(enabled)?;
                    sync_live_permission(&mut registry, &mut permissions, permission_mode);
                    Ok(tty::InteractiveReply::ActionApplied {
                        mode: Some(permission_mode),
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::RecordLocalCommand { command, output } => {
                    record_local_command(
                        &command,
                        output.as_deref(),
                        &mut messages,
                        &mut registry,
                        &mut session_state,
                    )?;
                    Ok(tty::InteractiveReply::Mode(None))
                }
                // `getNextPermissionMode` (`cyclePermissionMode` with the
                // TRANSCRIPT_CLASSIFIER feature off). Leaving plan mode drops
                // its automatic denials; `/plan` can enable plan mode outside
                // this arm, so the policy's `plan_mode` wins over the tracked
                // value when it is set.
                tty::InteractiveRequest::CycleMode => {
                    permission_mode = live_controls.cycle();
                    sync_live_permission(&mut registry, &mut permissions, permission_mode);
                    Ok(tty::InteractiveReply::Mode(Some(permission_mode)))
                }
                tty::InteractiveRequest::RefreshLive => {
                    permission_mode = live_controls.mode();
                    let updated = permissions.mode() != permission_mode
                        || permissions.plan_mode() != permission_mode.is_plan();
                    sync_live_permission(&mut registry, &mut permissions, permission_mode);
                    sync_busy_effort(&mut options, &mut models, &client, &mut registry)?;
                    refresh_busy_effort(&client, &registry);
                    if updated {
                        install_child_runner(
                            &mut registry,
                            &client,
                            &permissions,
                            &session_state,
                            &shutdown,
                            &queue,
                            &models,
                        )?;
                    }
                    Ok(tty::InteractiveReply::ActionApplied {
                        mode: Some(permission_mode),
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::AddDir { path, remember } => {
                    let project = std::env::current_dir()?;
                    let mut working_dirs = vec![commands::lexical_absolute(&project)];
                    working_dirs.extend(commands::configured_additional_directories(&project));
                    let absolute_path =
                        match commands::validate_directory_for_workspace(&path, &working_dirs) {
                            commands::AddDirectoryResult::Success { absolute_path } => {
                                absolute_path
                            }
                            other => {
                                return Err(anyhow::anyhow!(commands::add_dir_help_message(
                                    &other
                                )));
                            }
                        };
                    let message = if remember {
                        commands::persist_additional_directory(&project, &absolute_path)?;
                        format!(
                            "Added {} as a working directory and saved to local settings · /permissions to manage",
                            absolute_path.display()
                        )
                    } else {
                        registry.local.workspace_mut().add_root(&absolute_path)?;
                        format!(
                            "Added {} as a working directory for this session · /permissions to manage",
                            absolute_path.display()
                        )
                    };
                    Ok(tty::InteractiveReply::AddDir { message })
                }
                tty::InteractiveRequest::LoadProviderManager => {
                    let catalog = Settings::provider_catalog(&options)?;
                    display_routes = tui_catalog_routes(&catalog);
                    Ok(tty::InteractiveReply::ProviderManagerCatalog(catalog))
                }
                tty::InteractiveRequest::LoadStatus => {
                    let connected_mcp = registry
                        .mcp
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .server_names()
                        .len();
                    Ok(tty::InteractiveReply::Status {
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                        session: session_state
                            .session
                            .as_ref()
                            .map(|session| (session.id.clone(), session.name.clone())),
                        connected_mcp,
                    })
                }
                tty::InteractiveRequest::ProviderManager(action) => {
                    let (catalog, selected_provider_id) = apply_provider_manager_action(
                        &mut options,
                        &mut models,
                        &mut client,
                        &mut session_state,
                        &mut registry,
                        &mut permissions,
                        &shutdown,
                        &queue,
                        action,
                    )?;
                    display_routes = tui_catalog_routes(&catalog);
                    Ok(tty::InteractiveReply::ProviderManagerApplied {
                        catalog,
                        selected_provider_id,
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                    })
                }
                tty::InteractiveRequest::ModelTier(tier)
                | tty::InteractiveRequest::LoadModelPicker(
                    tty::model_picker::ModelPickerOrigin::Tier(tier),
                ) => {
                    let state = slash::wave_state(session_id.as_deref())?;
                    Ok(tty::model_tier::picker_catalog(
                        models.catalog(&options, &client)?,
                        state.tier_map().get(tier.as_str()),
                    ))
                }
                tty::InteractiveRequest::LoadModelTier => {
                    let mut state = slash::wave_state(session_id.as_deref())?;
                    state.model_override = Some(client.model());
                    Ok(tty::InteractiveReply::ModelTierSummary(
                        commands::model_tier_summary(&state),
                    ))
                }
                tty::InteractiveRequest::LoadModelPicker(_) => Ok(
                    tty::InteractiveReply::ModelCatalog(models.catalog(&options, &client)?),
                ),
                tty::InteractiveRequest::LoadEffortPicker => {
                    let mut notes = Vec::new();
                    if let Some(env) = model_runtime::EffortEnv::from_env() {
                        notes.push(format!(
                            "CLAUDE_CODE_EFFORT_LEVEL={} overrides this preference.",
                            env.label()
                        ));
                    }
                    if std::env::var("CLAUDE_CODE_DISABLE_THINKING")
                        .is_ok_and(|value| config::is_env_truthy(&value))
                    {
                        notes.push("CLAUDE_CODE_DISABLE_THINKING is active.".into());
                    }
                    Ok(tty::InteractiveReply::EffortPicker {
                        level: models.app_effort_level(),
                        report: session_effort_report(&client, &registry).label(),
                        override_note: (!notes.is_empty()).then(|| notes.join(" ")),
                    })
                }
                tty::InteractiveRequest::SelectEffort(selection) => {
                    let (level, saved) = apply_effort_selection(
                        &selection,
                        &mut options,
                        &mut models,
                        &mut session_state,
                    )?;
                    let preference = (level != "auto").then_some(level);
                    registry.effort = models.request_effort();
                    registry.rich |= preference.is_some();
                    client.clear_effort_rejections();
                    refresh_busy_effort(&client, &registry);
                    let scope = if saved { "saved" } else { "this session only" };
                    Ok(tty::InteractiveReply::EffortSelected {
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                        notice: format!(
                            "Effort set to {level} ({scope}). {}",
                            session_effort_report(&client, &registry).description()
                        ),
                    })
                }
                tty::InteractiveRequest::LoadExport => {
                    let session = session_state
                        .session
                        .as_ref()
                        .context("session persistence is disabled")?;
                    Ok(tty::InteractiveReply::Export {
                        content: commands::export_session_text(session),
                        filename: commands::export_default_filename(session),
                    })
                }
                tty::InteractiveRequest::LoadContext => {
                    let data = context_breakdown_panel(
                        &options,
                        &client,
                        &registry,
                        &permissions,
                        &session_state,
                        &messages,
                        &plugin_dirs,
                    )?;
                    let width = crossterm::terminal::size()
                        .map(|(width, _)| width)
                        .unwrap_or(80);
                    let theme = crate::tty::theme::Theme::from_settings();
                    let rendered = crate::tty::context_panel::render(&data, width, &theme);
                    Ok(tty::InteractiveReply::ContextPanel(
                        crate::tty::ui::lines(&rendered.buffer).join("\n"),
                    ))
                }
                tty::InteractiveRequest::SelectModel(selection) => {
                    if let tty::model_picker::ModelPickerOrigin::Tier(tier) = selection.origin {
                        let mut state = slash::wave_state(session_id.as_deref())?;
                        state.model_override = Some(client.model());
                        let summary = commands::save_model_tier(
                            &state,
                            tier,
                            selection.model.as_deref(),
                            selection.provider_id.as_deref(),
                        )?;
                        commands::refresh_model_selection(|| {
                            install_child_runner(
                                &mut registry,
                                &client,
                                &permissions,
                                &session_state,
                                &shutdown,
                                &queue,
                                &models,
                            )
                        })?;
                        return Ok(tty::InteractiveReply::ModelSelected {
                            client: tui_client_identity(
                                &client,
                                &options,
                                &display_routes,
                                &registry,
                            ),
                            notice: Some(summary),
                        });
                    }
                    let notice = models.apply(&mut options, &mut client, selection)?;
                    // A live model swap must refresh the deployment facts the
                    // footer, `/context`, and auto-compact read. Startup warms
                    // only the initially selected model; without this a switch
                    // to an opaque 1M gateway model keeps the 200k fallback.
                    client.warm_deployment_limits(&client.model());
                    if let Some(session) = session_state.session.as_ref() {
                        client.set_session_id(session.id.clone());
                    }
                    let mut runtime = commands::slash_runtime();
                    runtime.model = options.model.clone();
                    commands::install_slash_runtime(runtime);
                    registry.effort = models.request_effort();
                    // A different model may accept the level the previous one
                    // rejected; the cached downgrade is scoped to the old model
                    // and must not survive the switch.
                    client.clear_effort_rejections();
                    install_child_runner(
                        &mut registry,
                        &client,
                        &permissions,
                        &session_state,
                        &shutdown,
                        &queue,
                        &models,
                    )?;
                    Ok(tty::InteractiveReply::ModelSelected {
                        client: tui_client_identity(&client, &options, &display_routes, &registry),
                        notice,
                    })
                }
                // `/resume` rename (`LogSelector.tsx:739-762`): persist the
                // custom title through the same session store the
                // `Action::Resume` arm uses, with the `/rename` validation.
                tty::InteractiveRequest::RenameSession { session_id, name } => {
                    let locator = session_state
                        .locator
                        .as_ref()
                        .context("session persistence is disabled")?;
                    commands::validate_session_name(&name)?;
                    let mut session = locator.load(&session_id)?;
                    let name = name.trim().to_owned();
                    session.name = Some(name.clone());
                    // `saveCustomTitle` appends to the transcript, so the
                    // session's modified time changes and a refreshed list
                    // resorts it; `touch` is the Rust clock equivalent.
                    session.touch();
                    locator.save(&session)?;
                    Ok(tty::InteractiveReply::Renamed { name })
                }
                // `/rewind` code-option gating: `canRestoreCode` is
                // `diffStatsForRestore?.filesChanged.length > 0`
                // (`MessageSelector.tsx:313`).
                tty::InteractiveRequest::RewindStats {
                    session_id: _,
                    indices,
                } => {
                    let file_history_enabled = registry.file_history.is_some();
                    let mut code_restore = Vec::new();
                    let mut diff_stats = Vec::new();
                    for index in indices {
                        let Some(stats) = registry.file_history.as_ref().and_then(|history| {
                            history
                                .diff_stats(&format!("message-count-{index}"))
                                .ok()
                                .flatten()
                        }) else {
                            continue;
                        };
                        let files = stats
                            .files_changed
                            .iter()
                            .map(|path| path.to_string_lossy().into_owned())
                            .collect::<Vec<_>>();
                        if !files.is_empty() {
                            code_restore.push(index);
                        }
                        diff_stats.push((
                            index,
                            tty::message_selector::RewindDiffStats {
                                files_changed: files,
                                insertions: stats.insertions,
                                deletions: stats.deletions,
                            },
                        ));
                    }
                    Ok(tty::InteractiveReply::RewindStats {
                        file_history_enabled,
                        code_restore,
                        diff_stats,
                    })
                }
                // `/rewind` restore arms: the host owns the session and
                // file-history writes, the picker only names the choice.
                tty::InteractiveRequest::Rewind(request) => {
                    let status = apply_rewind_request(
                        &client,
                        &mut registry,
                        &mut session_state,
                        &mut messages,
                        &mut permissions,
                        request,
                        &shutdown,
                    )?;
                    let mode = live_controls.set_host_mode(permissions.mode());
                    sync_live_permission(&mut registry, &mut permissions, mode);
                    Ok(tty::InteractiveReply::RewindDone { status })
                }
                tty::InteractiveRequest::LoadTasks => {
                    let tasks = registry.local.background_tasks()?;
                    let rows = tasks
                        .ids()
                        .into_iter()
                        .filter_map(|id| tasks.get(&id))
                        .map(|task| tty::BackgroundTaskRow {
                            id: task.id,
                            kind: task.task_type,
                            status: task.status,
                            description: task.description,
                            command: task.command,
                            exit_code: task.exit_code,
                        })
                        .collect();
                    Ok(tty::InteractiveReply::TaskRows { rows })
                }
                tty::InteractiveRequest::StopTask { task_id } => {
                    let tasks = registry.local.background_tasks()?;
                    let message = match tasks.stop(&task_id) {
                        Ok(task) => format!("Stopped task {}", task.id),
                        Err(error) => format!("{error:#}"),
                    };
                    Ok(tty::InteractiveReply::TaskStopped { task_id, message })
                }
                tty::InteractiveRequest::StopAllTasks => {
                    let tasks = registry.local.background_tasks()?;
                    let mut stopped = Vec::new();
                    for id in tasks.ids() {
                        let Some(task) = tasks.get(&id) else {
                            continue;
                        };
                        if task.task_type != "local_agent" || task.status != "running" {
                            continue;
                        }
                        let description = task.description.clone();
                        if tasks.stop(&id).is_ok() {
                            stopped.push((id, description));
                        }
                    }
                    Ok(tty::InteractiveReply::TasksStoppedAll { stopped })
                }
                tty::InteractiveRequest::LoadMcpMenu => {
                    let mcp = registry
                        .mcp
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut rows: Vec<tty::McpMenuRow> = mcp
                        .server_names()
                        .into_iter()
                        .map(|name| tty::McpMenuRow {
                            transport: registry
                                .mcp_entries
                                .iter()
                                .find(|entry| entry.name() == name)
                                .map(|entry| entry.transport_label().to_owned())
                                .unwrap_or_default(),
                            tools: mcp.server_tool_count(&name),
                            status: "connected".to_owned(),
                            name,
                        })
                        .collect();
                    for (name, transport) in mcp.disabled_servers() {
                        if !rows.iter().any(|row| row.name == name) {
                            rows.push(tty::McpMenuRow {
                                name,
                                status: "disabled".to_owned(),
                                transport,
                                tools: 0,
                            });
                        }
                    }
                    for name in mcp.needs_auth_servers() {
                        if !rows.iter().any(|row| row.name == name) {
                            rows.push(tty::McpMenuRow {
                                name,
                                status: "needs authentication".to_owned(),
                                transport: "unknown".to_owned(),
                                tools: 0,
                            });
                        }
                    }
                    Ok(tty::InteractiveReply::McpRows { rows })
                }
                tty::InteractiveRequest::ConnectIde { name, port } => {
                    let status = match commands::ide_connect_entry(port) {
                        Some(entry) => {
                            let mut mcp = registry
                                .mcp
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            match mcp.reconnect_server(&entry, registry.headers_helper) {
                                Ok(_) => {
                                    drop(mcp);
                                    registry.refresh_mcp_definitions();
                                    format!("Connected to {name}")
                                }
                                Err(error) => {
                                    format!("Failed to connect to {name}: {error:#}")
                                }
                            }
                        }
                        None => {
                            format!("Failed to connect to {name}: IDE lockfile disappeared")
                        }
                    };
                    Ok(tty::InteractiveReply::IdeConnected { status })
                }
                tty::InteractiveRequest::LoadTaskDetail { task_id } => {
                    let tasks = registry.local.background_tasks()?;
                    let output = tasks.read_output(&task_id);
                    Ok(tty::InteractiveReply::TaskDetail { task_id, output })
                }
            },
            initial_permission_mode,
            session_id.as_deref(),
            prefill.as_deref(),
            Some(initial_client),
            &shutdown,
            &plugin_dirs,
            &queue,
            registry_controls_for_tui,
        );
        commands::install_slash_runtime(previous_slash_runtime);
        interactive
    })();
    // The session's turn loop has returned: normal exit or shutdown, either way
    // any commands a producer left queued are stale. Persist their audit tail to
    // the session that produced it, then drop the queue before teardown.
    end_queue_audit_session(&queue);
    registry.sync_model_hooks(&client);
    let stop_hook = run_lifecycle_hook(
        &registry,
        hooks::HookEvent::Stop,
        serde_json::json!({
            "event": "Stop",
            "session_id": session_state.runtime_id(),
            "success": outcome.is_ok(),
        }),
        &lifecycle_cancel,
    )
    .and_then(|outcome| match outcome {
        HookOutcome::Block { reason } => bail!("stop hook blocked: {reason}"),
        HookOutcome::Diagnostic { message } => {
            eprintln!("codeness: stop hook: {message}");
            Ok(())
        }
        HookOutcome::Allow | HookOutcome::Modified { .. } => Ok(()),
    });
    // `SessionEnd` runs once per process, before MCP teardown so the hook can
    // still use the servers it was configured alongside.
    let session_end_note = run_lifecycle_hook(
        &registry,
        hooks::HookEvent::SessionEnd,
        serde_json::json!({
            "event": "SessionEnd",
            "session_id": session_state.runtime_id(),
            "success": outcome.is_ok(),
        }),
        &lifecycle_cancel,
    )
    .and_then(|outcome| match outcome {
        HookOutcome::Block { reason } => bail!("session end hook blocked: {reason}"),
        HookOutcome::Diagnostic { message } => {
            eprintln!("codeness: session end hook: {message}");
            Ok(())
        }
        HookOutcome::Allow | HookOutcome::Modified { .. } => Ok(()),
    })
    .err()
    .map(|error| format!("session end hook failed: {error:#}"));
    if let Some(note) = session_end_note {
        // Legacy never lets a `SessionEnd` hook decide the exit code:
        // `gracefulShutdown.ts:478-480` wraps the whole call in
        // `try { … } catch { /* Ignore SessionEnd hook exceptions (including
        // AbortError on timeout) */ }`, and `hooks.ts:4127-4133` reports an
        // unsuccessful hook by writing `SessionEnd hook [cmd] failed: …` to
        // stderr. Teardown has already produced the user's answer, so a hook that
        // timed out or exited non-zero must not turn a completed run into a
        // failure. Before this, a blocked or timed-out session-end hook propagated
        // out of `run()` as an error, which is why tightening the budget here was
        // the same change as breaking `migration_wave2`'s lifecycle test — the
        // legacy behavior is what makes a real cap affordable.
        eprintln!("codeness: {note}");
    }
    // Legacy's cleanup registry registers `shutdownLspServerManager`
    // (`src/entrypoints/init.ts:189`): every running language server is stopped
    // through the protocol before exit. `shutdownLspServerManager` logs and
    // swallows a failure (`manager.ts:267-289`), so this must not change the
    // exit code either; the deadline keeps a wedged server from pinning exit.
    if let Err(error) = registry
        .local
        .shutdown_lsp_pool(tools::lsp_tool::DEFAULT_SHUTDOWN_DEADLINE)
    {
        eprintln!("codeness: LSP server shutdown failed: {error:#}");
    }
    let cleanup = registry.close_mcp();
    match (outcome, stop_hook, cleanup) {
        (Err(error), Err(stop), Err(cleanup)) => Err(anyhow::anyhow!(
            "{error:#}; stop hook failed: {stop:#}; MCP shutdown failed: {cleanup:#}"
        )),
        (Err(error), Err(stop), _) => Err(anyhow::anyhow!("{error:#}; stop hook failed: {stop:#}")),
        (Err(error), _, Err(cleanup)) => Err(anyhow::anyhow!(
            "{error:#}; MCP shutdown failed: {cleanup:#}"
        )),
        (Err(error), _, _) => Err(error),
        (Ok(()), Err(stop), Err(cleanup)) => Err(anyhow::anyhow!(
            "stop hook failed: {stop:#}; MCP shutdown failed: {cleanup:#}"
        )),
        (Ok(()), Err(stop), _) => Err(stop.context("stop hook failed")),
        (Ok(()), _, Err(cleanup)) => Err(cleanup.context("MCP shutdown failed")),
        (Ok(()), Ok(()), Ok(())) => Ok(()),
    }
}

fn rebind_mcp_results(registry: &ToolRegistry, directory: Option<std::path::PathBuf>) {
    registry
        .mcp
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .rebind_large_output_directory(directory);
}

fn bind_private_agent_files(registry: &mut ToolRegistry, session_id: String) -> Result<bool> {
    if registry
        .private_agent_files
        .as_ref()
        .is_some_and(|(id, _)| id == &session_id)
    {
        return Ok(false);
    }
    let files = registry.local.begin_ephemeral_agent_session()?;
    let directory = files.path().join(mcp::TOOL_RESULTS_SUBDIR);
    // Serialize the switch with in-flight MCP calls before dropping the old root.
    rebind_mcp_results(registry, Some(directory.clone()));
    registry.budget.tool_results_dir = Some(directory);
    registry.budget.state = None;
    registry.private_agent_files = Some((session_id, files));
    Ok(true)
}

fn bind_session_task_outputs(registry: &mut ToolRegistry, state: &SessionState) -> Result<()> {
    let rebound =
        state.locator.is_none() && bind_private_agent_files(registry, state.runtime_id())?;
    let tasks = registry.local.background_tasks()?;
    if rebound {
        tools::shell_tools::install_task_output_dir(Some(tasks.tasks_dir().to_owned()));
    }
    Ok(())
}

fn session_task_notification_sink(
    queue: &TurnQueue,
) -> api::subagent_runner::TaskNotificationSink {
    let sink_queue = queue.clone();
    let session = queue.notification_session();
    Arc::new(move |value: &str| {
        // Detached workers can outlive /clear, /resume, and /branch. The
        // queue checks this captured identity under the same lock that resets
        // it, so a completion from an abandoned session is discarded.
        sink_queue.enqueue_task_notification_for_session(&session, value, None);
    })
}

fn install_child_runner(
    registry: &mut ToolRegistry,
    client: &ApiClient,
    permissions: &Permissions,
    state: &SessionState,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
    models: &model_runtime::ModelRuntime,
) -> Result<()> {
    registry.refresh_prompt_model(client);
    bind_session_task_outputs(registry, state)?;
    registry.local.set_advertised_tools(
        registry
            .definitions
            .iter()
            .filter(|tool| !permissions.is_blanket_denied(&tool.name))
            .map(|tool| tool.name.clone())
            .collect(),
    );
    let settings = client.settings_snapshot();
    // Child fast-mode intent AND the main client's fast-mode intent are one
    // rule (legacy `getInitialFastModeSetting`, `src/utils/fastMode.ts:149-165`):
    // `persisted_fast_mode_intent()`, the same `Some(bool)` the main client
    // got via `with_fast_mode`. `client_factory`
    // (`subagent_runner.rs:530-553`) builds a fresh `ApiClient` from
    // `settings` alone (default `None` intent), so without this the child
    // would run with no fast-mode intent even when the parent ran fast.
    // The factory signature is left UNCHANGED (it lives in
    // `subagent_runner.rs`, outside this lane); the intent is captured by
    // the wrapping closure at the call site instead, which
    // `SubagentRunnerImpl::with_client_factory` accepts as the same
    // `ClientFactory` type.
    let fast_mode = persisted_fast_mode_intent();
    let child_factory = api::subagent_runner::client_factory(
        settings.clone(),
        client.credential_refresher(),
        client.request_signer(),
        state.session.as_ref().map(|session| session.id.clone()),
    );
    let child_factory: api::subagent_runner::ClientFactory = std::sync::Arc::new(move || {
        let client = child_factory()?;
        Ok(client.with_fast_mode(Some(fast_mode)))
    });
    let paths = config::SettingsPaths::resolve_with_settings(
        commands::settings_override_argument().as_deref(),
    )?;
    let sources = if config::env_truthy("CLAUDE_CODE_SIMPLE") {
        config::get_enabled_setting_sources(&[])
    } else {
        config::enabled_setting_sources()
    };
    let routes = config::load_settings_with_errors(
        &paths,
        &sources,
        &config::local_policy_sources(&paths),
        plugins::plugin_settings_base().as_ref(),
    );
    let mut template = registry.local.clone();
    let model_settings = models.agent_model_settings(&routes.settings, &settings);
    let mut child_hooks = registry.hooks.clone();
    if let Some(live) = &registry.model_hooks {
        let endpoint = HookModelEndpoint::new(client, &model_settings);
        live.replace(endpoint.clone());
        // A running child on the old endpoint must not send its hooks to a new provider.
        ApiModelHookRunner::install(&mut child_hooks, endpoint);
        template.set_agent_hooks(Arc::new(child_hooks.clone()));
    }
    template.clear_subagent_runner();
    let host = Arc::new(
        api::subagent_runner::LocalToolsHost::new(Arc::new(std::sync::Mutex::new(template)))
            // Pin --settings (including claudeMdExcludes) and parent homes.
            // Each child re-resolves only cwd against its own Workspace root.
            .with_lazy_paths(paths.clone(), config::env_truthy("CLAUDE_CODE_SIMPLE"))
            // Legacy's `isLspConnected()` is process-global, so a child whose
            // tool list is re-computed sees the LSP tool. The pool itself is
            // already shared by the `LocalTools` clone above; this carries the
            // parent's advertisement gate so `definitions_for` can rebuild the
            // LSP definition on the child's wire.
            .with_lsp_enabled(tools::lsp_tool::enabled_from_env())
            .with_live_mode(registry.live_controls.clone())
            .with_permissions(Arc::new(permissions.clone()), PermissionContext::default()),
    );
    let runner = Arc::new(
        api::subagent_runner::SubagentRunnerImpl::new(
            settings.clone(),
            host,
            registry
                .local
                .agent_transcript_root(&settings.data_dir)
                .to_owned(),
        )
        .with_model_routes(model_tiers::AgentModelRoutes::from_settings(
            &model_settings,
            &settings,
        ))
        // Production children run under bounded resources. The runner used to
        // construct an unbounded runtime monitor and no turn fallback, so a
        // runaway child could spawn tools indefinitely.
        .with_agent_resource_limits(crate::agent_execution::ResourceLimits::default())
        .with_default_max_turns(Some(100))
        .with_mcp_servers(registry.mcp_entries.clone())
        .with_headers_helper_context(registry.headers_helper)
        // The session's hook set. Legacy's child shares
        // `toolUseContext.options.hooks` with the parent (`runAgent.ts:449`) and
        // every `execute*Hooks` reads the process-global session store, so a
        // subagent's `PreToolUse`/`PostToolUse` are the parent's hooks; the
        // background executor used to clone a runner with no hook set at all.
        .with_process_hooks(child_hooks)
        .with_cancel({
            let token = shutdown.cancellation_token();
            Arc::new(move || token.is_cancelled())
        })
        // Background-run completion -> turn-loop drain. Legacy's
        // `<task-notification>` bytes are built by `enqueueAgentNotification`
        // (`LocalAgentTask.tsx:197-262`) and pushed with
        // `enqueuePendingNotification` (`messageQueueManager.ts:142-149`,
        // priority `later`). The Rust producer is
        // `command_queue::TurnQueue::enqueue_task_notification`
        // (`command_queue.rs:479`); the real signature is
        // `(value: &str, agent_id: Option<&str>)` -- `None` is the main
        // thread, which is what the turn loop drains (`is_main_thread` +
        // `take_between_rounds` / `take_turn_end`, `command_queue.rs:352-396`).
        // `TurnQueue` is a cheap `Arc` clone (`command_queue.rs:426-434`),
        // so the sink holds the SAME inner `Mutex<CommandQueue>` the loop
        // drains -- main-thread notifications cannot be stranded on a second
        // queue. The sink receives only the rendered notification string;
        // it never sees a credential or provider payload by construction.
        .with_notification_sink(session_task_notification_sink(queue))
        .with_client_factory(child_factory),
    );
    registry.summary_state.model_settings = model_settings;
    let handle: Arc<dyn agents::SubagentRunner + Send + Sync> = runner.clone();
    let background: Arc<dyn api::subagent_runner::BackgroundAgentSpawner> = runner;
    registry.local.set_subagent_runner(handle);
    registry.local.set_background_spawner(background);
    registry.local.set_subagent_parent_turn(
        client.model(),
        &RichOptions {
            reasoning_effort: registry.effort.clone(),
            thinking_mode: registry.thinking_mode.clone(),
            thinking_budget_tokens: registry.thinking_budget_tokens,
            ..RichOptions::default()
        },
    );
    refresh_busy_effort(client, registry);
    Ok(())
}

/// A session-scoped background-consolidation executor: the Rust shape of the
/// `runForkedAgent` call at `autoDream.ts:224-233`, built from the same
/// settings snapshot the Agent tool's child runner uses.
///
/// The legacy fork shares the parent's cache key (`createCacheSafeParams`);
/// Rust has no fork-with-prompt-cache path, so the run reuses the ordinary
/// subagent machinery with the pieces that make the dream safe:
///
/// * the child's executor is rooted AT the memory dir with no additional
///   roots, and runs in `acceptEdits` mode, so the `Workspace` write gate
///   confines Edit/Write to the memory dir — the confinement half of
///   `createAutoMemCanUseTool` (`extractMemories.ts:206-213`) is enforced
///   structurally rather than by a policy string: a write outside the dir
///   fails the workspace check even though the mode allows edits;
/// * the child's advertised pool is the four legacy-pinned names
///   (`Read`/`Grep`/`Glob` unrestricted, `Bash` read-only). `Permissions` has
///   no per-command Bash rules in this build, so the dream's `Bash` runs
///   under the policy's default Ask, which in a child run (no prompt channel)
///   surfaces to the model as an error result — conservative, recorded as a
///   divergence in the lane notes;
/// * the SubagentStop/`completeDreamTask` UI wiring (the DreamTask registry)
///   has no Rust task type and `appendSystemMessage` has no Rust equivalent —
///   both recorded in the notes rather than faked.
struct DreamChildExecutor {
    settings: Settings,
    signer: Option<std::sync::Arc<dyn api::RequestSigner>>,
    system_prompt: String,
}

impl auto_dream::DreamExecutor for DreamChildExecutor {
    fn execute(&self, fire: &auto_dream::DreamFire) -> std::result::Result<(), String> {
        // The lock driver may fire with a missing memory dir; legacy creates
        // it inside the lock acquire (`consolidationLock.ts:71`). The dir
        // rides on the fire because the driver re-resolves it per turn, the
        // way legacy re-reads `getAutoMemPath()` per turn
        // (`autoDream.ts:211`).
        std::fs::create_dir_all(&fire.memory_dir).map_err(|error| error.to_string())?;
        let root = fire
            .memory_dir
            .canonicalize()
            .map_err(|error| format!("could not canonicalize the memory dir: {error}"))?;
        let local = LocalTools::new(&root).map_err(|error| format!("{error:#}"))?;
        let host = std::sync::Arc::new(
            api::subagent_runner::LocalToolsHost::new(std::sync::Arc::new(std::sync::Mutex::new(
                local,
            )))
            .with_permissions(
                std::sync::Arc::new(Permissions::default()),
                PermissionContext::default(),
            ),
        );
        let settings = self.settings.clone();
        // Same intent as the main client (`fastMode.ts:149-165`), captured
        // by the wrapping closure; the `client_factory` signature is
        // unchanged (see `install_child_runner`).
        let fast_mode = persisted_fast_mode_intent();
        let dream_factory = api::subagent_runner::client_factory(
            settings.clone(),
            Some(api::oauth_refresher_for(&self.settings.state_dir)),
            self.signer.clone(),
            None,
        );
        let dream_factory: api::subagent_runner::ClientFactory = std::sync::Arc::new(move || {
            let client = dream_factory()?;
            Ok(client.with_fast_mode(Some(fast_mode)))
        });
        let runner = api::subagent_runner::SubagentRunnerImpl::new(
            settings.clone(),
            host,
            settings.data_dir.clone(),
        )
        .with_client_factory(dream_factory);
        let request = agents::SubagentRequest {
            agent_id: format!("dream-{}", std::process::id()),
            session_id: fire
                .session_ids
                .first()
                .cloned()
                .unwrap_or_else(|| format!("dream-{}", std::process::id())),
            parent_tool_use_id: None,
            agent_type: "dream".to_owned(),
            system_prompt: self.system_prompt.clone(),
            initial_instructions: agents::SubagentInitialInstructions::Load,
            builtin_identity: None,
            model_from_agent_selector: false,
            prompt: fire.prompt.clone(),
            // `createAutoMemCanUseTool` pins Read/Grep/Glob unrestricted and
            // Bash read-only; the model sees exactly this pool.
            tools: vec![
                "Read".to_owned(),
                "Grep".to_owned(),
                "Glob".to_owned(),
                "Bash".to_owned(),
            ],
            model: None,
            model_tier: None,
            effort: None,
            // `acceptEdits`: writes pre-approved but still workspace-bound to
            // the memory dir.
            //
            // THIS COMMENT USED TO SAY "Bash stays at the policy's Ask, which a
            // child run resolves to an error result — no prompt channel exists",
            // and that was true when it was written. The Bash permission branch
            // (`Permissions::decide_rule` -> `check_bash_permission`) landed after
            // it, so a READ-ONLY command now ALLOWS on this path instead of
            // dead-ending. Measured in
            // `permissions::tests::the_dream_childs_bash_allows_read_only_and_denies_the_rest`,
            // which drives exactly the policy this executor builds
            // (`Permissions::default()` then `apply_mode(AcceptEdits)`).
            //
            // What REMAINS divergent, and is NOT fixed here: legacy's
            // `createAutoMemCanUseTool` (extractMemories.ts:193-202) DENIES a
            // non-read-only Bash with a specific sentence ("Only read-only shell
            // commands are permitted in this context (ls, find, grep, cat, stat,
            // wc, head, tail, and similar)"), and the model sees that text. This
            // port can only ASK, and a child has no prompt channel. Expressing the
            // custom denial needs a text-carrying variant in `DecisionReason`
            // (`permissions.rs:46`, a fixed enum today) — a cross-file change, so
            // it is recorded rather than attempted here.
            permission_mode: Some("acceptEdits".to_owned()),
            max_turns: None,
            cwd: root.clone(),
            additional_contexts: Vec::new(),
            initial_user_message: None,
            is_async: false,
            background: false,
            // Hand-assembled, not built through `build_subagent_request`, so
            // no parent-pool re-check applies (`SubagentRequest` docs).
            parent_advertised_tools: None,
            critical_system_reminder: None,
        };
        agents::SubagentRunner::run(&runner, &request)
            .map(|_| ())
            .map_err(|error| format!("consolidation fork failed: {error:#}"))
    }
}

/// Fallback when the session has no auto-memory prompt body to run the dream
/// under. Kept separate from the real default prompt so the driver never
/// invents memory instructions; the text is deliberately generic.
const DEFAULT_DREAM_SYSTEM_PROMPT: &str =
    "You are a background memory consolidation agent. Follow the user message exactly.";

/// `MemoryEnvironment::capture` (private in `prompt_memory.rs`) reimplemented
/// against the same six variables and the same read shape; kept here rather
/// than exported there because that file is another lane's ownership and the
/// dream driver is its only external reader.
fn capture_memory_environment() -> prompt_memory::MemoryEnvironment {
    let read = |name: &str| std::env::var(name).ok();
    prompt_memory::MemoryEnvironment {
        disable_auto_memory: read("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
        simple: read("CLAUDE_CODE_SIMPLE"),
        remote: read("CLAUDE_CODE_REMOTE"),
        remote_memory_dir: read("CLAUDE_CODE_REMOTE_MEMORY_DIR"),
        path_override: read("CLAUDE_COWORK_MEMORY_PATH_OVERRIDE"),
        extra_guidelines: read("CLAUDE_COWORK_MEMORY_EXTRA_GUIDELINES"),
    }
}

/// The legacy per-turn `executeAutoDream` call from `stopHooks.ts:155`, on the
/// real filesystem. Rebuilt per turn from the live inputs exactly where
/// legacy re-reads them: `isAutoMemoryEnabled`
/// (`prompt_memory::is_auto_memory_enabled`, env + merged settings), the
/// `autoDreamEnabled` setting and the `tengu_onyx_plover` payload from
/// `cachedGrowthBookFeatures` in the merged settings
/// (`config::load_settings_with_errors` carries the cache file through; this
/// build never talks to GrowthBook itself). KAIROS has no Rust process state
/// and remote mode resolves through the same `CLAUDE_CODE_REMOTE` env the
/// memory gate reads, so those two inputs feed [`auto_dream::GateInputs`]
/// directly.
fn maybe_run_auto_dream(registry: &mut ToolRegistry, client: &ApiClient, state: &SessionState) {
    // The driver needs *this run's* session: legacy reads `getSessionId()`
    // to exclude the current transcript from the scan
    // (`autoDream.ts:163-165`), and `getProjectDir(getOriginalCwd())` needs
    // the session's recorded cwd. A sessionless run — Rust's
    // `--no-session-persistence`, or the unit-test doubles — has no faithful
    // inputs, so the block is skipped outright rather than guessing;
    // legacy has no sessionless print mode to be compared against. This is
    // also what keeps scripted test runs from ever touching a real
    // `~/.codeness` consolidation lock.
    let Some(session) = state.session.as_ref() else {
        return;
    };
    // Settings-chain homes for this run: the print/TUI paths resolve them at
    // startup the same way (`--settings` honored); with no explicit override
    // the ambient chain is exactly what the legacy runner reads.
    let Ok(paths) = config::SettingsPaths::resolve_with_settings(None) else {
        return;
    };
    let environment = capture_memory_environment();
    let policy = config::local_policy_sources(&paths);
    let enabled_sources = config::enabled_setting_sources();
    let merged =
        config::load_settings_with_errors(&paths, &enabled_sources, &policy, None).settings;
    let auto_memory_enabled = prompt_memory::is_auto_memory_enabled(&environment, &merged);
    // `getIsRemoteMode()` (`bootstrap/state.ts`) has no Rust process state;
    // `CLAUDE_CODE_REMOTE` is what sets it (`is_auto_memory_enabled` reads the
    // same variable), so this is the faithful read, not a guess.
    let remote_mode = config::env_truthy("CLAUDE_CODE_REMOTE");
    let setting = merged
        .get("autoDreamEnabled")
        .and_then(serde_json::Value::as_bool);
    let gb = merged
        .get("cachedGrowthBookFeatures")
        .and_then(|features| features.get(auto_dream::FEATURE_GATE_NAME));
    let thresholds = auto_dream::thresholds_from_gb(gb);
    let gates_open = auto_dream::gate_open(&auto_dream::GateInputs {
        kairos_active: false, // no Rust KAIROS state; recorded in the notes
        remote_mode,
        auto_memory_enabled,
        auto_dream_enabled: auto_dream::is_auto_dream_enabled(setting, gb),
    });
    let memory = prompt_memory::resolve_memory_directories(
        &paths,
        &environment,
        config::home_dir().as_deref(),
        &policy,
    );
    let settings = client.settings_snapshot();
    // The Rust-native session store, which is what the session gate scans for
    // consolidation signal (see `auto_dream::sessions_touched_since`).
    let sessions_dir = settings.data_dir.join("sessions");
    // The transcript directory the prompt advertises for Phase 2 searching —
    // legacy's `getProjectDir(getOriginalCwd())`.
    let transcript_dir = session::legacy_config_home()
        .map(|home| session::legacy_project_dir(&home, &paths.cwd))
        .unwrap_or_else(|_| sessions_dir.clone());
    // The system prompt body the dream fork runs under: the auto-memory
    // section of the session's default prompt (legacy's cache-safe fork
    // inherits the parent prompt, `createCacheSafeParams`). With no memory
    // prompt — auto memory off — the dream gates are closed anyway, so the
    // generic fallback only ever runs in a mis-set-up session.
    let system_prompt = registry
        .default_prompt
        .as_ref()
        .and_then(|prompt| prompt.input.memory.clone())
        .unwrap_or_else(|| DEFAULT_DREAM_SYSTEM_PROMPT.to_owned());
    let executor = DreamChildExecutor {
        settings,
        signer: client.request_signer(),
        system_prompt,
    };
    // The per-cwd project scope legacy gets from its directory layout
    // (`getProjectDir(getOriginalCwd())`); the Rust store is flat, so the
    // session's own recorded cwd narrows the scan the same way. A session
    // with no recorded cwd scans the whole store (the legacy no-cwd resume
    // quirk, `latest_for_cwd`'s older-records note, in the safe direction).
    let dream_paths = auto_dream::DreamPaths {
        memory_dir: &memory.write,
        sessions_dir: &sessions_dir,
        transcript_dir: &transcript_dir,
        current_session_id: Some(session.id.as_str()),
        session_cwd: session.metadata.cwd.as_deref(),
    };
    let probe = native_installer::SystemProcessProbe;
    let outcome = registry.auto_dream.run_turn(
        auto_dream::now_ms(),
        &dream_paths,
        &thresholds,
        gates_open,
        false,
        std::process::id() as i64,
        |pid| native_installer::is_process_running(&probe, pid),
        Some(&executor),
    );
    if let auto_dream::DreamOutcome::FailedRolledBack { .. } = &outcome {
        eprintln!("codeness: [autoDream] fork failed; lock rolled back");
    }
}

/// The legacy per-turn `executeExtractMemories` call from `stopHooks.ts:141-153`,
/// rebuilt from live inputs at the same point legacy re-reads them:
/// `feature('EXTRACT_MEMORIES')`, `isExtractModeActive()`, `isAutoMemoryEnabled`,
/// `getIsRemoteMode`, the `tengu_bramble_lintel` throttle and the
/// `tengu_moth_copse` prompt switch.
///
/// `EXTRACT_MEMORIES` is a bundle flag that measures FALSE in this restore
/// (`.tmp-vim-probe/feature-all-gates.json`), so the shipped default is closed
/// exactly as legacy's is. [`extract_memories::feature_enabled`] also honours
/// the explicit `CODENESS_EXTRACT_MEMORIES` opt-in, the same device
/// `CODENESS_TEAM_MEMORY_DIR` uses for `TEAMMEM`; unset, this function returns
/// after one env read.
///
/// The extractor runs synchronously here, like `maybe_run_auto_dream`: the fork
/// blocks on provider I/O, so a `-p` run cannot exit mid-extraction. Legacy's
/// fire-and-forget promise plus `print.ts:968 drainPendingExtraction` exists to
/// prevent exactly that; the Rust order makes the drain window empty.
fn maybe_run_extract_memories(registry: &mut ToolRegistry, client: &ApiClient) {
    if !extract_memories::feature_enabled() {
        return;
    }
    let Ok(paths) = config::SettingsPaths::resolve_with_settings(None) else {
        return;
    };
    let environment = capture_memory_environment();
    let policy = config::local_policy_sources(&paths);
    let enabled_sources = config::enabled_setting_sources();
    let merged =
        config::load_settings_with_errors(&paths, &enabled_sources, &policy, None).settings;
    let auto_memory_enabled = prompt_memory::is_auto_memory_enabled(&environment, &merged);
    let gates = extract_memories::GateInputs::from_cached_settings(
        &merged,
        true, // checked by the caller; `execute` re-checks
        None, // this is the main turn loop, never a subagent
        auto_memory_enabled,
        config::env_truthy("CLAUDE_CODE_REMOTE"),
        commands::slash_non_interactive(),
    );
    // `isExtractModeActive()` — the stop-hook gate. `execute` re-checks
    // `tengu_passport_quail` itself, exactly like legacy's two layers.
    if !extract_memories::extract_mode_active(&gates) {
        return;
    }
    let memory = prompt_memory::resolve_memory_directories(
        &paths,
        &environment,
        config::home_dir().as_deref(),
        &policy,
    );
    let system_prompt = registry
        .default_prompt
        .as_ref()
        .and_then(|prompt| prompt.input.memory.clone())
        .unwrap_or_else(|| extract_memories::DEFAULT_EXTRACT_SYSTEM_PROMPT.to_owned());
    let executor = extract_memories::SubagentExtractionExecutor {
        settings: client.settings_snapshot(),
        signer: client.request_signer(),
        system_prompt,
    };
    // `feature('TEAMMEM')` is measured FALSE in this restore, so the combined
    // prompt and the team-count arm stay closed. The parameters remain explicit
    // so the enabled arms are the ones the unit tests drive.
    let team_enabled = extract_memories::team_memory_enabled(
        false,
        auto_memory_enabled,
        extract_memories::herring_clock_from_settings(&merged),
    );
    let outcomes = registry.extract_memories.execute(
        &registry.history,
        &gates,
        &memory.write,
        extract_memories::throttle_turns_from_settings(&merged),
        extract_memories::skip_index_from_settings(&merged),
        team_enabled,
        &executor,
    );
    for outcome in outcomes {
        if let extract_memories::ExtractionOutcome::Finished {
            memory_paths,
            team_count,
            ..
        } = outcome
        {
            if !memory_paths.is_empty() {
                // No `appendSystemMessage` sink exists in this CLI; the paths
                // are recorded on stderr rather than fabricated into a UI row.
                eprintln!(
                    "codeness: [extractMemories] saved {} memories (team: {team_count})",
                    memory_paths.len()
                );
            }
        }
    }
    // `print.ts:968 drainPendingExtraction()` — the legacy shutdown seam.
    // `execute` already blocked on the fork, so this observes Idle; it stays
    // because the contract is "await every handed-out extraction", and a future
    // asynchronous executor must not silently skip the drain.
    let drained = registry
        .extract_memories
        .drain_pending_extraction(extract_memories::DEFAULT_DRAIN_TIMEOUT_MS);
    if drained == extract_memories::DrainOutcome::TimedOut {
        eprintln!("codeness: [extractMemories] drain timed out");
    }
}

/// `/context`'s per-category panel — the one production consumer of
/// [`context_breakdown`].
///
/// Every input below is read from live session state; the three legacy numbers
/// that have no Rust producer are left absent rather than guessed, and each is
/// named at its field. The category totals come from the real count-tokens API
/// (`client.count_messages_tokens_with_api`), which is legacy's only source for
/// them — where that call cannot answer (non-Anthropic providers, network
/// error), the module's `unwrap_or(0)` plus the `> 0` row gate make the
/// category *disappear*, exactly as legacy's `null` → `|| 0` does.
fn context_breakdown_panel(
    options: &Options,
    client: &ApiClient,
    registry: &ToolRegistry,
    permissions: &Permissions,
    state: &SessionState,
    messages: &[Message],
    plugin_dirs: &[std::path::PathBuf],
) -> Result<context_breakdown::ContextData> {
    // --- the injected counter: legacy's countMessagesTokensWithAPI (:140) ----
    let counter = |req: &context_breakdown::ApiCountRequest| -> Option<i64> {
        client
            .count_messages_tokens_with_api(&req.messages, &req.tools)
            .map(|tokens| tokens as i64)
    };
    // Legacy's token counter is a provider call. Without a credential it
    // returns null immediately; attempting the request here made `/context`
    // sit on retries with the inline frame cleared. Fall back to the
    // deterministic estimates, which are what codeness paints in that state.
    let api_count: Option<&dyn Fn(&context_breakdown::ApiCountRequest) -> Option<i64>> =
        (turn_credentials_present(options, client) && resolved_key_is_present(&client.api_key()))
            .then_some(&counter);

    let cwd = std::env::current_dir()?;
    context_breakdown_data(
        options,
        &client.model(),
        api_count,
        registry,
        permissions,
        state,
        messages,
        &cwd,
        plugin_dirs,
    )
}

/// Build the analyzer's inputs from live session/registry state.
///
/// The counter is a parameter rather than a client so this function — the whole
/// wiring under test — can be exercised with legacy's both-paths-null behaviour
/// (`None`) or a deterministic fake, without a socket.
#[allow(clippy::too_many_arguments)]
fn context_breakdown_data(
    options: &Options,
    model: &str,
    api_count: Option<&dyn Fn(&context_breakdown::ApiCountRequest) -> Option<i64>>,
    registry: &ToolRegistry,
    permissions: &Permissions,
    state: &SessionState,
    messages: &[Message],
    cwd: &std::path::Path,
    plugin_dirs: &[std::path::PathBuf],
) -> Result<context_breakdown::ContextData> {
    // --- tools: the pool legacy hands the analyzer, NOT the array the turn sends ---
    // `context.tsx:52` passes `options.tools`, which is `assembleToolPool`'s output:
    // blanket-denied tools removed (`getTools` + `filterToolsByDenyRules`,
    // `src/tools.ts:345-367`) but DEFERRED tools still present — the deferred/request
    // split happens later, at send time. The analyzer itself splits loaded-vs-deferred
    // inside each counter. Feeding it `request_tools` here (which drops every deferred
    // tool that has not been discovered) made `deferred_builtin_tokens`
    // (`context_breakdown.rs:977`, `all_total - loaded_total`) identically zero, so the
    // two deferred `/context` rows were structurally unreachable. The carried/found set
    // still matters for what a turn SENDS; it must not filter what we MEASURE.
    let tool_pool: Vec<ToolDefinition> = registry
        .definitions
        .iter()
        .filter(|tool| !permissions.is_blanket_denied(&tool.name))
        .cloned()
        .collect();
    let mcp_always_load: std::collections::HashMap<String, bool> = registry
        .mcp
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .definitions()
        .into_iter()
        .map(|tool| (tool.name.clone(), !mcp::is_deferred_mcp_tool(&tool)))
        .collect();
    let tools: Vec<context_breakdown::BreakdownTool> = tool_pool
        .iter()
        .map(|tool| {
            let is_mcp = mcp::is_mcp_tool_name(&tool.name);
            context_breakdown::BreakdownTool {
                name: tool.name.clone(),
                is_mcp,
                always_load: if is_mcp {
                    mcp_always_load.get(&tool.name).copied().unwrap_or(false)
                } else {
                    false
                },
                input_schema: tool.input_schema.clone(),
                input_json_schema: None,
                description: tool.description.clone(),
            }
        })
        .collect();
    let deferred_builtin_tool_names = registry
        .deferred_tools
        .iter()
        .filter(|name| !mcp::is_mcp_tool_name(name))
        .cloned()
        .collect::<Vec<_>>();

    // --- loaded tools: names used in `tool_use` blocks (:444, :681) ----------
    // The turn loop's live history is the conversation the model saw; a session
    // restored before the first turn falls back to the persisted transcript so
    // `/context` after `/resume` is not empty.
    let history: &[api::RichMessage] = if registry.history.is_empty() {
        state
            .session
            .as_ref()
            .map(|session| session.rich_history.as_slice())
            .unwrap_or(&[])
    } else {
        registry.history.as_slice()
    };
    let loaded_tool_names = context_breakdown::loaded_tool_names_from_rich(history);

    // --- messages: the rich history is the only block-carrying list here -----
    let breakdown_messages = context_breakdown::messages_from_rich(history);

    // --- system prompt: the same section list the turn actually sends --------
    let system_prompt_parts = registry.context_system_prompt_parts(messages);

    // --- memory files: legacy's `filterInjectedMemoryFiles(await getMemoryFiles())`
    // (`src/utils/analyzeContext.ts:329`). That filter keys on `type`, dropping
    // `AutoMem`/`TeamMem` ONLY when the `tengu_moth_copse` gate is on, and the gate's
    // default is `false` (`src/utils/claudemd.ts:1142-1151`) — so at default settings
    // legacy's row INCLUDES the auto-memory index. That is why the index is appended
    // below rather than left in `context.user`: it is genuinely in the prompt (injected
    // as a user message by `ConversationContext::request_messages`, `context.rs:110-116`)
    // and legacy counts it here, not in `Messages` (which only walks
    // `originalMessages`/`messages`, and never sees this synthetic message).
    // The `globs` predicate is NOT that filter — `MemoryType` has no `AutoMem` variant
    // at all (`config.rs:1186-1191`), so `files` can never contain the index. The filter
    // is kept because rules carrying `paths:` are dropped at load on the eager path
    // (`agents.rs:3285-3287`) but `globs` IS populated on others (`agents.rs:3107`,
    // `:3446`); whether any of those can reach this list is not established here.
    let mut memory_files: Vec<context_breakdown::BreakdownMemoryFile> = registry
        .context
        .files
        .iter()
        .filter(|file| file.globs.is_none())
        .map(|file| context_breakdown::BreakdownMemoryFile {
            path: file.path.to_string_lossy().into_owned(),
            file_type: file.kind.as_str().to_owned(),
            content: file.content.clone(),
        })
        .collect();
    // `MemoryIndex.content` is already frontmatter-stripped, HTML-comment-stripped and
    // truncated to the line/byte caps, because legacy truncates `AutoMem` content the
    // same way before counting it (`claudemd.ts:381-385`). Re-reading the file would
    // over-count relative to what the model receives.
    if let Some(index) = registry
        .default_prompt
        .as_ref()
        .and_then(|p| p.index.as_ref())
    {
        memory_files.push(context_breakdown::BreakdownMemoryFile {
            path: index.path.to_string_lossy().into_owned(),
            file_type: "AutoMem".to_owned(),
            content: index.content.clone(),
        });
    }

    // --- custom agents: the roster the Skill/Task tool sees (:738) ----------
    let roster =
        agents::load_agents_with_plugins(&agents::default_setting_sources(), plugin_dirs).all;
    let agents_input: Vec<context_breakdown::BreakdownAgent> = agents::active_agents(&roster)
        .iter()
        .map(context_breakdown::agent_breakdown_input)
        .collect();

    // --- skills: (name, source label, description, whenToUse) (:994) --------
    // `countSkillTokens` counts `getLimitedSkillToolCommands(cwd)`
    // (`analyzeContext.ts:567`), which is `getSkillToolCommands(cwd)`
    // (`src/tools/SkillTool/prompt.ts:213-215`). That array is
    // `getCommands(cwd)` — `[...bundledSkills, ..., ...skillDirCommands, ...]`
    // (`commands.ts:457-477`) — filtered to prompt commands that are
    // model-invocable (`!disableModelInvocation`, `:576-577`). So the bundled
    // registry leads and the skill-directory walk follows; this port previously
    // emitted only the walk, which is why `/context` listed one skill where
    // legacy listed the two bundled ones as well (`SL-CTX-TABLES`, measured
    // 2026-11-25: legacy `update-config` 173 + `simplify` 23).
    //
    // A bundled skill's `source` is `'bundled'` (`bundledSkills.ts:88-89`),
    // which `getSourceDisplayName` (`settings/constants.ts:46-65`) has no case
    // for, so its template literal renders the string `undefined` — the exact
    // cell the legacy probe prints. `is_enabled_now` drops `keybindings-help`
    // when its runtime gate is shut, matching `getCommands`' enabled filter.
    let mut skills: Vec<(String, String, String, String)> = skills::bundled_skills()
        .into_iter()
        .filter(|skill| !skill.disable_model_invocation && skill.is_enabled_now())
        .map(|skill| {
            (
                skill.name.to_owned(),
                "undefined".to_owned(),
                skill.description.to_owned(),
                skill.when_to_use.unwrap_or_default().to_owned(),
            )
        })
        .collect();
    // The tagged walk is the same root list `skill_roots` returns, with each
    // root's loader-asserted scope attached; `discover_tagged` selection and
    // order are unchanged (`skills.rs:1326-1332`). Without it `metadata.source`
    // is `None`, and the Skills table's Source column would have nothing
    // legacy-valid to print. Plugin skills are still absent here — this walk
    // takes no `plugin_dirs` — which is the documented undercount at `:2777`.
    skills.extend(context_breakdown::skill_breakdown_inputs(
        skills::discover_tagged(&skills::skill_roots_tagged(cwd)),
    ));

    // --- window / threshold: the live model's real numbers ------------------
    let context_window = compact::model_context_window(model);
    let window_override = std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|raw| compact::js_parse_int_radix10(&raw));
    let percent_override = std::env::var("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").ok();
    let auto_compact_enabled = compact::is_auto_compact_enabled_for_process();
    let auto_compact_threshold = if auto_compact_enabled {
        Some(compact::auto_compact_threshold(
            context_window,
            compact::model_max_output_tokens(model),
            window_override,
            percent_override.as_deref(),
        ))
    } else {
        None
    };

    let inputs = context_breakdown::BreakdownInputs {
        system_prompt_parts,
        memory_files,
        tools,
        agents: agents_input,
        messages: breakdown_messages,
        context_window,
        auto_compact_enabled,
        auto_compact_threshold,
        // Legacy's `skipReservedBuffer` reads the REACTIVE_COMPACT /
        // tengu_cobalt_raccoon / CONTEXT_COLLAPSE gates; none is ported, so
        // the honest value is the one they all take when off.
        skip_reserved_buffer: false,
        // Both flags carry one value, and that is faithful, not a shortcut.
        // Legacy calls `isToolSearchEnabled` twice (`analyzeContext.ts:388` and
        // `:672`) but hands BOTH calls the same full `tools` array (`:390`,
        // `:674` — the `builtInTools`/MCP-filtered locals are built afterwards
        // for the split, they are not the argument), plus the same model,
        // permission context and agents. The only difference is the `source`
        // label, which `toolSearch.ts:390` accepts and uses solely in
        // `logForDebugging` strings (`:455`, `:463`); `mcpToolCount` at `:392`
        // and `checkAutoThreshold` at `:445` both read that same array. So the
        // two calls cannot return different booleans in legacy either, and Rust's
        // one `search_enabled` (from `tool_discovery::enabled` over the full
        // `registry.definitions`) matches both.
        tool_search_defers_builtin: registry.search_enabled,
        tool_search_defers_mcp: registry.search_enabled,
        deferred_builtin_tool_names,
        loaded_tool_names,
        skills,
        // DELIBERATELY ZERO, and the panel therefore prints no command tally.
        // Legacy's `totalCommands`/`includedCommands` are both
        // `getSkillToolCommands(cwd).length` (`SkillTool/prompt.ts:202-207`), so
        // deriving them needs a count of that exact set. The `skills` rows above
        // are NOT that set: `skill_roots` walks no `plugin_dirs`, and it never
        // sees `skills::bundled_skills()`, which lives in a separate global
        // registry (`init_bundled_skills`, main.rs:372) — legacy's array includes
        // both (`commands.ts:574-587`). Counting `skills.len()` would understate
        // every session with plugin or bundled skills, which is a fabricated
        // number rather than an absent one. `command_registry::catalog` is not a
        // substitute either: it leads with built-ins, which that filter drops via
        // `source !== 'builtin'`, and its `DiscoveredCommand` carries no
        // `loaded_from`/`when_to_use`, so the rest of the predicate cannot be
        // evaluated from it.
        //
        // Zero is also what legacy's own `:535` passes — but there it is the
        // no-Skill-tool early return, unreachable in effect because the same
        // branch zeroes `slashCommandTokens` and `:1360` hides the block at 0.
        // So this is a documented gap, not a faithful render; see
        // `context_breakdown::command_info_from_skills` for what a real producer
        // would have to return.
        total_commands: 0,
        included_commands: 0,
        user_type_ant: std::env::var("USER_TYPE").as_deref() == Ok("ant"),
        claude_code_simple: options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE"),
        // `getCurrentUsage(originalMessages ?? messages)` (`:1163`): the newest
        // assistant turn's usage. `registry.last_usage` is that response's
        // usage, so the displayed total matches the status line instead of the
        // category estimate. Absent usage keeps legacy's estimate fallback.
        api_usage: registry
            .last_usage
            .as_ref()
            .and_then(context_breakdown::api_usage_from_usage),
        model: model.to_owned(),
        terminal_width: crossterm::terminal::size().ok().map(|(w, _)| w as i64),
        boundary_marker: context_breakdown::SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
        api_count,
    };

    Ok(context_breakdown::analyze_context(&inputs))
}

/// The `> 0`-gated markdown table of [`context_breakdown::ContextData`].
///
/// Mirrors legacy's non-interactive renderer, `formatContextAsMarkdownTable`
/// (`src/commands/context/context-noninteractive.ts:106-325`): header, then
/// every category with `tokens > 0` except Free space and the Autocompact
/// buffer (both appended after the loop, `:168-186`), each as
/// `tokens / rawMaxTokens * 100` at one decimal (`:164`). The detail blocks
/// follow in legacy's order — MCP Tools (`:192`), [ANT-ONLY] System Tools
/// (`:203`), [ANT-ONLY] System Prompt Sections (`:218`), Custom Agents
/// (`:233`), Memory Files (`:270`), Skills (`:281`) and the [ANT-ONLY] Message
/// Breakdown (`:292`).
///
/// The ant-only blocks are gated twice: `data.system_tools` /
/// `data.system_prompt_sections` are `Some` only when the producer's
/// `user_type_ant` was true (`analyzeContext.ts:1353-1358`), and the breakdown
/// reads the echoed flag. An external build therefore cannot print one.
///
/// `formatTokens(count)` (`src/utils/format.ts:133-135`).
///
/// `{notation:'compact', maximumFractionDigits:1}` under `en-US` renders
/// `196`→`196`, `1000`→`1.0K`, `33000`→`33.0K`, `166804`→`166.8K`,
/// `200000`→`200.0K`, `1000000`→`1.0M`. `formatNumber` lowercases and
/// `formatTokens` then removes the first `.0`, giving `1k`, `33k`, `166.8k`,
/// `200k`, `1m` — exactly the cells the legacy probe prints. The
/// `minimumFractionDigits` flip at 1000 (`formatNumber`'s
/// `shouldUseConsistentDecimals`) is invisible after the `.0` strip, so one
/// one-decimal pass is enough.
///
/// `Intl` rounds halves away from zero; `f64::format` rounds to the nearest
/// representable and can tie-to-even. Integer token counts almost never land on
/// an exact half of a compact unit; none of the measured cells do.
fn format_token_count(count: i64) -> String {
    let absolute = count.unsigned_abs();
    let (divisor, suffix) = if absolute >= 1_000_000_000_000 {
        (1_000_000_000_000_f64, "t")
    } else if absolute >= 1_000_000_000 {
        (1_000_000_000_f64, "b")
    } else if absolute >= 1_000_000 {
        (1_000_000_f64, "m")
    } else if absolute >= 1_000 {
        (1_000_f64, "k")
    } else {
        return count.to_string();
    };
    format!("{:.1}{suffix}", count as f64 / divisor).replace(".0", "")
}

/// Every token cell goes through [`format_token_count`], legacy's `formatTokens`
/// (`src/utils/format.ts:133-135` → `formatNumber`): `Intl.NumberFormat('en-US',
/// {notation:'compact', maximumFractionDigits:1, minimumFractionDigits: ...})`
/// lowercased, with the first `.0` removed. That is what turns the measured
/// `**Tokens:** 196 / 200k` and `| Free space | 166.8k |` into bytes, so the
/// plain-integer cells this function used to print were a visible divergence
/// (`SL-CTX-TABLES`).
pub(crate) fn context_breakdown_render(data: &context_breakdown::ContextData) -> String {
    let mut out = String::from("## Context Usage\n\n");
    out += &format!("**Model:** {}  \n", data.model);
    out += &format!(
        "**Tokens:** {} / {} ({}%)\n\n",
        format_token_count(data.total_tokens),
        format_token_count(data.raw_max_tokens),
        data.percentage
    );
    let visible: Vec<&context_breakdown::ContextCategory> = data
        .categories
        .iter()
        .filter(|cat| {
            cat.tokens > 0
                && cat.name != context_breakdown::FREE_SPACE_CATEGORY_NAME
                && cat.name != context_breakdown::RESERVED_CATEGORY_NAME
        })
        .collect();
    if !visible.is_empty() {
        out += "### Estimated usage by category\n\n";
        out += "| Category | Tokens | Percentage |\n|----------|--------|------------|\n";
        for cat in &visible {
            // legacy: `((cat.tokens / rawMaxTokens) * 100).toFixed(1)`
            // (`context-noninteractive.ts:164`) — unclamped, no NaN guard.
            let percent = cat.tokens as f64 / data.raw_max_tokens as f64 * 100.0;
            out += &format!(
                "| {} | {} | {:.1}% |\n",
                cat.name,
                format_token_count(cat.tokens),
                percent
            );
        }
        for name in [
            context_breakdown::FREE_SPACE_CATEGORY_NAME,
            context_breakdown::RESERVED_CATEGORY_NAME,
        ] {
            if let Some(cat) = data
                .categories
                .iter()
                .find(|cat| cat.name == name && cat.tokens > 0)
            {
                let percent = cat.tokens as f64 / data.raw_max_tokens as f64 * 100.0;
                out += &format!(
                    "| {} | {} | {:.1}% |\n",
                    cat.name,
                    format_token_count(cat.tokens),
                    percent
                );
            }
        }
        out += "\n";
    }
    if !data.mcp_tools.is_empty() {
        out += "### MCP Tools\n\n| Tool | Server | Tokens |\n|------|--------|--------|\n";
        for tool in &data.mcp_tools {
            out += &format!(
                "| {} | {} | {} |\n",
                tool.name,
                tool.server_name,
                format_token_count(tool.tokens)
            );
        }
        out += "\n";
    }
    if let Some(tools) = &data.system_tools {
        if !tools.is_empty() {
            out += "### [ANT-ONLY] System Tools\n\n| Tool | Tokens |\n|------|--------|\n";
            for tool in tools {
                out += &format!("| {} | {} |\n", tool.name, format_token_count(tool.tokens));
            }
            out += "\n";
        }
    }
    if let Some(sections) = &data.system_prompt_sections {
        if !sections.is_empty() {
            out += "### [ANT-ONLY] System Prompt Sections\n\n| Section | Tokens |\n|---------|--------|\n";
            for section in sections {
                out += &format!(
                    "| {} | {} |\n",
                    section.name,
                    format_token_count(section.tokens)
                );
            }
            out += "\n";
        }
    }
    if !data.agents.is_empty() {
        out += "### Custom Agents\n\n| Agent Type | Source | Tokens |\n|------------|--------|--------|\n";
        for agent in &data.agents {
            out += &format!(
                "| {} | {} | {} |\n",
                agent.agent_type,
                agent_source_display(&agent.source),
                format_token_count(agent.tokens)
            );
        }
        out += "\n";
    }
    if !data.memory_files.is_empty() {
        out += "### Memory Files\n\n| Type | Path | Tokens |\n|------|------|--------|\n";
        for file in &data.memory_files {
            out += &format!(
                "| {} | {} | {} |\n",
                file.file_type,
                file.path,
                format_token_count(file.tokens)
            );
        }
        out += "\n";
    }
    if let Some(skills) = &data.skills {
        if skills.tokens > 0 && !skills.skill_frontmatter.is_empty() {
            out += "### Skills\n\n| Skill | Source | Tokens |\n|-------|--------|--------|\n";
            for skill in &skills.skill_frontmatter {
                out += &format!(
                    "| {} | {} | {} |\n",
                    skill.name,
                    skill.source,
                    format_token_count(skill.tokens)
                );
            }
            out += "\n";
        }
    }
    if data.user_type_ant {
        out += "### [ANT-ONLY] Message Breakdown\n\n| Category | Tokens |\n|----------|--------|\n";
        out += &format!(
            "| Tool calls | {} |\n| Tool results | {} |\n| Attachments | {} |\n\
             | Assistant messages (non-tool) | {} |\n| User messages (non-tool-result) | {} |\n\n",
            format_token_count(data.message_breakdown.tool_call_tokens),
            format_token_count(data.message_breakdown.tool_result_tokens),
            format_token_count(data.message_breakdown.attachment_tokens),
            format_token_count(data.message_breakdown.assistant_message_tokens),
            format_token_count(data.message_breakdown.user_message_tokens),
        );
        if !data.message_breakdown.tool_calls_by_type.is_empty() {
            out += "#### Top Tools\n\n| Tool | Call Tokens | Result Tokens |\n|------|-------------|---------------|\n";
            for tool in &data.message_breakdown.tool_calls_by_type {
                out += &format!(
                    "| {} | {} | {} |\n",
                    tool.name,
                    format_token_count(tool.call_tokens),
                    format_token_count(tool.result_tokens)
                );
            }
            out += "\n";
        }
        if !data.message_breakdown.attachments_by_type.is_empty() {
            out += "#### Top Attachments\n\n| Attachment | Tokens |\n|------------|--------|\n";
            for attachment in &data.message_breakdown.attachments_by_type {
                out += &format!(
                    "| {} | {} |\n",
                    attachment.name,
                    format_token_count(attachment.tokens)
                );
            }
            out += "\n";
        }
    }
    out
}

/// Legacy's Custom Agents source column (`context-noninteractive.ts:249-271`).
///
/// Unknown values pass through verbatim, matching that switch's `default` arm.
/// Note this table spells `policySettings` as `Policy`, while the Skills table
/// reuses `getSourceDisplayName`, which calls it `Managed`; the two legacy
/// tables genuinely differ.
fn agent_source_display(source: &str) -> &str {
    match source {
        "projectSettings" => "Project",
        "userSettings" => "User",
        "localSettings" => "Local",
        "flagSettings" => "Flag",
        "policySettings" => "Policy",
        "plugin" => "Plugin",
        "built-in" => "Built-in",
        other => other,
    }
}

fn sync_live_permission(
    registry: &mut ToolRegistry,
    permissions: &mut Permissions,
    mode: permissions::PermissionMode,
) {
    permissions.apply_mode(mode);
    registry.local.plan_state_mut().set_mode(mode);
    registry
        .approvals
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .mode = None;
    let mut runtime = commands::slash_runtime();
    runtime.session_bypass_permissions = mode == permissions::PermissionMode::BypassPermissions;
    commands::install_slash_runtime(runtime);
}

fn enter_plan_for_action(registry: &mut ToolRegistry, permissions: &mut Permissions) -> bool {
    let entering = match &registry.live_controls {
        Some(live) => live.enter_plan(),
        None => !registry.local.plan_state().mode().is_plan(),
    };
    sync_live_permission(registry, permissions, permissions::PermissionMode::Plan);
    entering
}

/// The report `/status` prints for the process's own conversation.
///
/// Legacy's `Settings/Status.tsx:20-31` renders `getSessionId()` — the live
/// process session — so the report must take `state.session`, never
/// `latest_for_cwd`: after `/resume <older>` the store's newest record belongs
/// to a different conversation, and before any record exists (persistence
/// disabled) there is no session row to print. The `codeness status` subcommand
/// keeps its cwd lookup through [`commands::status_text`]; this seam is only
/// for a process that has a live session to describe.
fn status_report(state: &SessionState) -> Result<String> {
    commands::status_text_for_session(state.session.as_ref())
}

/// The report `/cost` prints, sourced from the live conversation.
///
/// With a session, every conversation-scoped number comes from that record
/// (the F10 fix); without one (`--no-session-persistence`), the in-memory
/// transcript the turn loop is holding is the live conversation, so it stands
/// in rather than reaching for a session file that describes a different run.
fn cost_report(state: &SessionState, messages: &[Message], rich_history: &[RichMessage]) -> String {
    match state.session.as_ref() {
        Some(session) => commands::cost_text(session),
        None => commands::cost_text_for_transcript(messages, rich_history),
    }
}

/// Run the `/reload-plugins` follow-up work the session owes.
///
/// Legacy reinitializes the LSP manager inside the plugin refresh
/// (`src/utils/plugins/refresh.ts:145`), from the one choke point every
/// dispatch site reaches — print (`main.rs:2689`), the initial interactive
/// prompt and the TUI (whose dispatch lives in `tty.rs`).
///
/// The trigger is the process-wide generation the `/reload-plugins` handler
/// bumps (`commands.rs:17577`), not the action's identity: the dispatch
/// result is an `Action::Message` that carries none. That also makes this
/// idempotent per reload — a second call with nothing pending returns `false`
/// without touching the pool — which is what lets [`handle_action`] call it
/// both before the action (a reload raised by another site) and after it (the
/// reload THIS action just raised).
///
/// Returns `true` when a reload was consumed. The caller uses it to refresh the
/// subagent tool host, which otherwise keeps the old pool `Arc`.
fn refresh_after_plugin_reload(
    registry: &mut ToolRegistry,
    client: &ApiClient,
    permissions: &Permissions,
    state: &SessionState,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
    options: &Options,
    plugin_dirs: &[std::path::PathBuf],
    models: &model_runtime::ModelRuntime,
) -> bool {
    if !registry.plugin_reload_pending() {
        return false;
    }
    // Re-resolve the per-turn skill listing's plugin directories from the
    // options, not from the caller's list.
    //
    // Copying `plugin_dirs` here kept the STARTUP resolution, so a plugin
    // enabled or installed mid-session never reached the listing: the reload
    // generation flipped, `refresh_after_plugin_reload` ran, and the list it
    // re-copied was the one computed before the change. `active_plugin_dirs` is
    // the same call `run()` makes at startup, and `options` is already in scope,
    // so the reload path now agrees with a fresh process.
    //
    // Legacy's trigger chain, verified end to end: `/reload-plugins` →
    // `refreshActivePlugins` (`src/utils/plugins/refresh.ts:76`) →
    // `clearAllCaches()` → `clearCommandsCache()` (`cacheUtils.ts:44-50`) →
    // `getSkillToolCommands.cache.clear()` (`commands.ts:531-534`), so the next
    // `getSkillToolCommands` call re-runs `loadAllPluginsCacheOnly()`
    // (`loadPluginCommands.ts:847`). A stale list here is the divergence.
    registry.plugin_dirs =
        plugins::active_plugin_dirs(options).unwrap_or_else(|_| plugin_dirs.to_vec());
    registry.refresh_lsp_after_plugin_reload(
        options.settings.as_deref(),
        plugin_dirs,
        options.bare,
    );
    // The hook half is swapped by the command handler itself
    // (`commands.rs:17597`), so it must be re-merged even when the LSP pool is
    // gated off and `refresh_lsp_after_plugin_reload` answered `false`
    // (`manager.ts:226-231`).
    registry.refresh_plugin_hooks();
    if let Err(error) = install_child_runner(
        registry,
        client,
        permissions,
        state,
        shutdown,
        queue,
        models,
    ) {
        eprintln!("codeness: subagent tool host refresh after plugin reload failed: {error:#}");
    }
    true
}

/// Legacy's synthetic `assistant` frame for a local command
/// (`main.tsx`'s `createAssistantMessage` on the `<synthetic>` model). Written
/// directly rather than through `StructuredMessage::Assistant` because that
/// envelope carries only `{type, message:{role,content}, parent_tool_use_id}`;
/// legacy's frame additionally carries the message id/model/usage block that a
/// consumer of `-p --verbose` sees.
/// Write legacy's `<local-command-stderr>` user frame for a failed local
/// command (`processSlashCommand.tsx:747-758`).
///
/// The measured bytes (`.loop/parity-loop/probes/verify/slash/slash-068.legacy.out`,
/// 2026-11-24) are `{"type":"user","message":{"role":"user","content":"<local-command-stderr>Error: …</local-command-stderr>"},`
/// with `content` as a **string** (not a text block) and `isReplay:true`, so
/// this is written directly rather than through `OutputWriter::write_message`
/// (whose user arm always wraps blocks in an array and has no `isReplay`).
fn write_local_command_stderr(state: &SessionState, message: &str) -> Result<()> {
    use std::io::Write as _;
    let session_id = state.runtime_id();
    let frame = local_command_stderr_frame(&session_id, message);
    let encoded = crate::json::stringify_js(&frame)
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let mut out = io::stdout();
    writeln!(out, "{encoded}")?;
    out.flush()?;
    Ok(())
}

/// The measured `<local-command-stderr>` frame as a value, so the exact wire
/// shape (`content` is a string, `isReplay` is true) is unit-testable.
fn local_command_stderr_frame(session_id: &str, message: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": format!("<local-command-stderr>{message}</local-command-stderr>")
        },
        "session_id": session_id,
        "parent_tool_use_id": null,
        "uuid": api::new_uuid(),
        "timestamp": crate::attachments::now_iso8601(),
        "isReplay": true
    })
}

fn write_synthetic_assistant(session_id: &str, text: &str) -> Result<()> {
    use std::io::Write as _;
    let frame = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": api::new_uuid(),
            "container": null,
            "model": "<synthetic>",
            "role": "assistant",
            "stop_reason": "stop_sequence",
            "stop_sequence": "",
            "type": "message",
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                "service_tier": null,
                "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0},
                "inference_geo": null,
                "iterations": null,
                "speed": null
            },
            "content": [{"type": "text", "text": text}]
        },
        "parent_tool_use_id": null,
        "session_id": session_id,
        "uuid": api::new_uuid()
    });
    let encoded = crate::json::stringify_js(&frame)
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let mut out = io::stdout();
    writeln!(out, "{encoded}")?;
    out.flush()?;
    Ok(())
}

/// Marker error for a headless command whose legacy answer is the
/// unauthenticated skill refusal: the frames are already on stdout, so `main`
/// must exit 1 without the generic `codeness:` stderr line.
#[derive(Debug)]
struct HeadlessUnauthenticated;

impl std::fmt::Display for HeadlessUnauthenticated {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Not logged in · Please run /login")
    }
}

impl std::error::Error for HeadlessUnauthenticated {}

/// Emit legacy's unauthenticated-skill terminal. Returns the marker error the
/// caller propagates to `main` for rc 1 without extra stderr.
fn emit_unauthenticated_skill(state: &SessionState, format: OutputFormat) -> Result<anyhow::Error> {
    let text = "Not logged in · Please run /login";
    if format != OutputFormat::StreamJson {
        println!("{text}");
        return Ok(HeadlessUnauthenticated.into());
    }
    let session_id = state.runtime_id();
    write_synthetic_assistant(&session_id, text)?;
    let accounting = api::ProviderAccounting::current();
    let envelope = serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "duration_ms": 0u64,
        "duration_api_ms": accounting.duration_ms,
        "num_turns": 1u64,
        "result": text,
        "stop_reason": "stop_sequence",
        "session_id": session_id,
        "total_cost_usd": accounting.total_cost_usd,
        "usage": accounting.cumulative_usage,
        "modelUsage": {},
        "permission_denials": [],
        "fast_mode_state": "off",
        "uuid": api::new_uuid()
    });
    use std::io::Write as _;
    let encoded = crate::json::stringify_js(&envelope)
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let mut out = io::stdout();
    writeln!(out, "{encoded}")?;
    out.flush()?;
    Ok(HeadlessUnauthenticated.into())
}

/// Emit one local (non-model) slash command's answer the way legacy's headless
/// print path does.
///
/// Probed 2026-11-24 against `src/bootstrap-entry.ts -p "/context"
/// --output-format stream-json --verbose`: legacy writes a synthetic
/// `assistant` line and then a single terminal `result` envelope. Text output
/// keeps the plain line legacy's default `-p` format writes.
///
/// `assistant_text` is `Some` for the commands whose local handler returns an
/// assistant-visible message (`/context`, `/cost`, `/heapdump`,
/// `/release-notes`); it is the same text as `result_text` unless legacy's two
/// frames differ (the empty-session `/compact` error carries the sentence only
/// in the assistant frame).
fn print_tui_system_message(message: &str) {
    let mut lines = message.lines();
    match lines.next() {
        Some(first) if !first.is_empty() => println!("  \u{23bf}  {first}"),
        _ => println!("  \u{23bf}  (no content)"),
    }
    for line in lines {
        println!("     {line}");
    }
    println!();
}

fn emit_local_slash_answer(
    writer: &OutputWriter,
    state: &SessionState,
    format: OutputFormat,
    result_text: &str,
    assistant_text: Option<&str>,
    num_turns: u64,
) -> Result<()> {
    if format != OutputFormat::StreamJson {
        // Legacy's text arm writes `result` verbatim and always appends a
        // newline (`print.ts` success branch), so an empty result is one bare
        // newline — the probed `/compact` and `/update-config` shape.
        println!("{result_text}");
        return Ok(());
    }
    let session_id = state.runtime_id();
    if let Some(text) = assistant_text {
        write_synthetic_assistant(&session_id, text)?;
    }
    // RunStats' unset fields are filled from the live provider accounting by the
    // writer (zeros here: a local command made no request), so only the
    // caller-owned facts are set.
    let mut stats = output::RunStats::default();
    stats.num_turns = Some(num_turns);
    stats.stop_reason = Some(None);
    stats.permission_denials = Some(Vec::new());
    stats.fast_mode_state = Some("off".to_owned());
    stats.session_id = Some(session_id);
    writer.write_final_result_with_stats(result_text, &stats, &mut io::stdout())?;
    Ok(())
}

fn is_disabled_builtin(name: &str, context: &command_registry::CommandContext) -> bool {
    command_registry::lookup(name).is_some() && !command_registry::is_invocable_in(name, context)
}

/// Legacy's headless unknown-skill terminal: `result: "Unknown skill: <name>"`,
/// `is_error: false`, `num_turns: 1`, rc 0 (probed 2026-11-24; the same bytes
/// for `/status`, `/help` and any other name outside the headless surface).
fn emit_unknown_skill(
    writer: &OutputWriter,
    state: &SessionState,
    format: OutputFormat,
    name: &str,
) -> Result<()> {
    let text = format!("Unknown skill: {name}");
    emit_local_slash_answer(writer, state, format, &text, None, 1)
}

/// Does this session carry a credential legacy's turn path accepts?
///
/// The decision itself is `auth::turn_has_credential`; this wrapper only
/// resolves the session's settings chain, its OAuth home, and whether an
/// explicit provider profile supplies the key. Legacy refuses a turn with no
/// credential BEFORE the provider request (`INVALID_API_KEY_ERROR_MESSAGE`,
/// `src/services/api/errors.ts:156`), which is why the TUI never paints a
/// working spinner in that state.
fn turn_credentials_present(options: &Options, client: &ApiClient) -> bool {
    // The live client is the authority on what the next request will send.
    // `Settings` has already resolved an env key, provider profile, OAuth
    // token, or request signer by this point; a credential that reached the
    // client must not be refused by a provenance replay that is narrower than
    // the resolver (for example a selected OpenAI-compatible route).
    if resolved_key_is_present(&client.api_key()) || client.request_signer().is_some() {
        return true;
    }
    let settings = client.settings_snapshot();
    let Ok(paths) = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())
    else {
        // An unreadable settings chain must not silently stop a run that
        // `Settings::load` already accepted.
        return true;
    };
    // The stored `oauth.json` lives in the writable home; fall back to the
    // resolved state root (not the `--settings` document root) when
    // `auth::config_dir()` cannot answer.
    let config_dir = auth::config_dir().unwrap_or_else(|_| settings.state_dir.clone());
    // Only a SELECTED PROVIDER PROFILE is a custom endpoint in legacy's sense.
    // `settings.provider` also becomes `Some` for an explicit `--provider`
    // family on the default first-party endpoint, where a generic
    // `CODENESS_API_KEY` is not a legacy credential. More importantly,
    // `settings.api_key` is merely "something resolved a key": it includes the
    // Rust-only `CODENESS_API_KEY`/`ANTHROPIC_API_KEY` names that the TUI audit
    // proved legacy refuses. Let `auth::turn_has_credential` decide provenance,
    // and pass only the selected-profile fact as its custom-endpoint escape.
    let custom_provider = config::Settings::provider_catalog(options)
        .map(|catalog| catalog.current_provider_id.is_some())
        .unwrap_or(false)
        || config::Settings::has_explicit_provider_route(options);
    auth::turn_has_credential(false, false, &paths, &config_dir, custom_provider)
}

struct TuiProfileRoute {
    name: String,
    base: String,
    wire: api::ProviderKind,
}

fn tui_profile_routes(config: &serde_json::Value) -> Vec<TuiProfileRoute> {
    config["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let name = row["name"].as_str()?.trim();
            let base = row["base_url"]
                .as_str()
                .or_else(|| config["base_url"].as_str())?;
            let format = row["api_format"].as_str().unwrap_or("anthropic");
            let raw = row["provider"]
                .as_str()
                .or_else(|| config["provider"].as_str())
                .unwrap_or(format);
            let mut wire = api::ProviderKind::from_name(raw)?;
            if wire == api::ProviderKind::OpenAiChat && format == "openai_responses" {
                wire = api::ProviderKind::OpenAiResponses;
            }
            (!name.is_empty() && !base.is_empty()).then(|| TuiProfileRoute {
                name: name.to_owned(),
                base: base.to_owned(),
                wire,
            })
        })
        .collect()
}

fn tui_catalog_routes(catalog: &config::ProviderCatalog) -> Vec<TuiProfileRoute> {
    catalog
        .providers
        .iter()
        .filter_map(|row| {
            Some(TuiProfileRoute {
                name: row.name.clone(),
                base: row.base_url.clone()?,
                wire: row
                    .provider
                    .unwrap_or_else(|| api::ProviderKind::from_format(row.api_format)),
            })
        })
        .collect()
}

fn session_effort_report(client: &ApiClient, registry: &ToolRegistry) -> api::EffortReport {
    client.effort_report(&RichOptions {
        reasoning_effort: registry.effort.clone(),
        thinking_mode: registry.thinking_mode.clone(),
        thinking_budget_tokens: registry.thinking_budget_tokens,
        ..Default::default()
    })
}

fn tui_client_identity(
    client: &ApiClient,
    options: &Options,
    routes: &[TuiProfileRoute],
    registry: &ToolRegistry,
) -> tty::ClientIdentity {
    let settings = client.settings_snapshot();
    let wire = client.provider();
    let scheme = api::adapter_for(wire).auth_scheme();
    let credential = match scheme {
        api::AuthScheme::Signed if client.request_signer().is_some() => {
            tty::CredentialStatus::Signer
        }
        api::AuthScheme::Signed => tty::CredentialStatus::NotConfigured,
        _ if !resolved_key_is_present(&settings.api_key) => tty::CredentialStatus::NotConfigured,
        api::AuthScheme::Bearer | api::AuthScheme::AnthropicBearer => tty::CredentialStatus::Bearer,
        api::AuthScheme::AnthropicApiKey if settings.bearer_auth => tty::CredentialStatus::Bearer,
        _ => tty::CredentialStatus::ApiKey,
    };
    let mut matching = routes.iter().filter(|route| {
        route.wire == wire
            && route.base.trim_end_matches('/') == settings.base_url.trim_end_matches('/')
    });
    let profile =
        if options.base_url.is_some() || options.provider.is_some() || options.api_format.is_some()
        {
            None
        } else {
            matching
                .next()
                .filter(|_| matching.next().is_none())
                .map(|route| route.name.clone())
        };
    tty::ClientIdentity {
        model: settings.model,
        effort: session_effort_report(client, registry),
        usage: registry.last_usage.clone(),
        wire,
        credential,
        profile,
        account_route: wire == api::ProviderKind::Anthropic
            && client.is_first_party_endpoint()
            && settings.bearer_auth,
    }
}

fn resolved_key_is_present(api_key: &str) -> bool {
    !api_key.trim().is_empty()
}

/// Does the live client carry anything legacy counts as authentication?
///
/// Bedrock and Vertex use a request signer instead of an API key, so checking
/// `settings.api_key` alone would report those configured sessions as empty
/// and let the first-run wizard reappear on every launch.
fn session_has_credential(client: &ApiClient) -> bool {
    resolved_key_is_present(&client.api_key()) || client.request_signer().is_some()
}

/// Optional startup metadata discovery. It may perform one bounded `/models`
/// request against a self-hosted endpoint.
///
/// A first-party endpoint needs a credential before the listing can answer,
/// so a fresh launch with no key must not spend the probe timeout on a 401 and
/// should paint the editor immediately. An operator-run gateway is different:
/// a local proxy or a keyless relay routinely serves `/models` without any
/// auth, and it is the ONLY source of that deployment's real window. Skipping
/// the probe there left a published 1M deployment reading as the conservative
/// 200k default for the whole session — the footer, `/context` and auto-compact
/// all believed it had a fifth of its real room.
fn warm_startup_deployment_limits(client: &ApiClient) {
    if startup_probe_allowed(client) {
        client.warm_deployment_limits(&client.model());
    }
}

fn startup_probe_allowed(client: &ApiClient) -> bool {
    // A request signer (Bedrock or Vertex) is deliberately excluded: those
    // endpoints do not publish an OpenAI-style `/models` listing, so probing
    // one only burns its timeout. The check comes first because such a client
    // also counts as self-hosted, and letting it through would reintroduce the
    // probe this gate used to skip.
    if client.request_signer().is_some() {
        return false;
    }
    resolved_key_is_present(&client.api_key()) || client.is_self_hosted()
}

fn credential_marks_onboarding(status: tty::CredentialStatus) -> bool {
    !matches!(
        status,
        tty::CredentialStatus::NotChecked | tty::CredentialStatus::NotConfigured
    )
}

/// A session that already carries a usable credential must not be trapped in
/// the first-run provider wizard on its next launch.
fn mark_onboarding_complete_if_configured(configured: bool) {
    if !configured {
        return;
    }
    let Ok(paths) = config::SettingsPaths::resolve() else {
        return;
    };
    // The TUI's onboarding host reads this exact native file. Marking only the
    // legacy read-only config would leave the wizard visible on the next line.
    let file = paths.native_config_file();
    let defaults = config::default_global_config();
    let backup_dir = paths.backup_dir();
    // A failure to persist this convenience marker must not abort a session.
    let _ = config::update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        complete_onboarding(config);
        Ok(())
    });
}

/// Rebuild the live main client from the configuration `/login` just wrote.
///
/// The login dialog persists `oauth.json`, a Console API key, or a compatible
/// provider row; the running [`ApiClient`] captured its credential, endpoint
/// and model at construction and cannot see any of those writes. Rebuilding
/// here is what makes the first prompt after a successful `/login` work
/// without restarting the process. The split from the caller keeps a reload
/// failure recoverable: the previous client is only replaced after the new
/// settings, credential and model reconcile successfully.
fn reload_session_after_login(
    options: &Options,
) -> Result<(ApiClient, model_runtime::ModelRuntime)> {
    reload_session_after_credential_change(options, true)
}

fn reload_session_after_logout(
    options: &Options,
) -> Result<(ApiClient, model_runtime::ModelRuntime)> {
    reload_session_after_credential_change(options, false)
}

fn reload_session_after_credential_change(
    options: &Options,
    require_credential: bool,
) -> Result<(ApiClient, model_runtime::ModelRuntime)> {
    // Use the same tolerant session load the interactive startup uses: a
    // stale provider row must not make a successful login un-adoptable in this
    // process (the next launch would repair it, but the current editor should
    // not have to wait for a restart).
    let (settings, catalog) = Settings::load_for_session(options, true)?;
    let mut candidate = match settings.provider {
        Some(kind) => ApiClient::new_for_provider(settings.clone(), kind)?,
        None => ApiClient::new(settings.clone())?,
    }
    .with_fast_mode(Some(persisted_fast_mode_intent()));
    candidate.enable_oauth_refresh();
    if require_credential && !session_has_credential(&candidate) {
        bail!(
            "the completed login did not persist a usable credential; run /login again or restart codeness"
        );
    }
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let mut models = model_runtime::ModelRuntime::with_catalog(
        options,
        &candidate.settings_snapshot(),
        paths,
        catalog,
    )?;
    models.reconcile_client(options, &mut candidate)?;
    Ok((candidate, models))
}

fn complete_onboarding(config: &mut serde_json::Value) {
    config["hasCompletedOnboarding"] = serde_json::Value::Bool(true);
    config["lastOnboardingVersion"] =
        serde_json::Value::String(env!("CARGO_PKG_VERSION").to_owned());
}

























































































































































































































































































































































































































































































/// Refuse a turn with legacy's unauthenticated text and exit semantics.
///
/// The TUI commits the local answer to scrollback and returns to the composer.
/// Headless callers use the existing legacy terminal emitter
/// (`-p` text prints the line and exits 1; stream-json emits the synthetic
/// `assistant` + terminal `result`), which `main()` maps to a silent rc 1 via
/// `HeadlessUnauthenticated`.
fn refuse_turn(options: &Options, state: &SessionState, prompt: &str) -> Result<()> {
    if tty::busy_turn::busy_turn_active() {
        if prompt.trim_start().starts_with('/') {
            tty::report_system_result(auth::NOT_LOGGED_IN_MESSAGE);
        } else {
            tty::record_scrollback_entry(tty::TranscriptEntry::user(prompt.to_owned()));
            tty::report_turn_event(tty::TurnEvent::TurnFinished);
            tty::write_interactive_answer(auth::NOT_LOGGED_IN_MESSAGE, &mut io::stdout())?;
            tty::record_scrollback_entry(tty::TranscriptEntry::assistant(
                auth::NOT_LOGGED_IN_MESSAGE.to_owned(),
            ));
        }
        return Ok(());
    }
    Err(emit_unauthenticated_skill(state, options.output_format)?)
}

fn persist_provider_api_key(options: &Options, provider_id: &str, api_key: &str) -> Result<()> {
    let catalog = Settings::provider_catalog(options)?;
    let root = match catalog.backend {
        config::ProviderCatalogBackend::Codeness => config::codeness_custom_provider_root()
            .context("cannot locate the Codeness provider store (set CLAUDE_CONFIG_DIR)")?,
        config::ProviderCatalogBackend::Native => {
            // The key is PERSISTED here (`config.json` / `.credentials.json`),
            // so it belongs in the writable home. A `--settings` document root
            // is for reading only and must not receive a stored credential.
            Settings::load_for_interactive(options)?.state_dir
        }
    };
    if catalog.backend == config::ProviderCatalogBackend::Codeness {
        return config::update_codeness_provider_api_key(&root, provider_id, api_key);
    }
    let secure_path = root.join(".credentials.json");
    auth::update_private_credential_document(&secure_path, |secure| {
        let mut providers = secure
            .get("customApiEndpoint")
            .and_then(|endpoint| endpoint.get("providers"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut found = false;
        for provider in &mut providers {
            if provider.get("id").and_then(serde_json::Value::as_str) == Some(provider_id) {
                found = true;
                if api_key.is_empty() {
                    if let Some(object) = provider.as_object_mut() {
                        object.remove("apiKey");
                    }
                } else {
                    provider["apiKey"] = serde_json::Value::String(api_key.to_owned());
                }
            }
        }
        if !found && !api_key.is_empty() {
            providers.push(serde_json::json!({"id": provider_id, "apiKey": api_key}));
        }
        let next = serde_json::json!({
            "currentProviderId": catalog.current_provider_id,
            "providers": providers,
        });
        let persisted =
            custom_api_storage::persist_custom_api_providers(&next, &serde_json::json!({}));
        secure["customApiEndpoint"] = persisted.secure_document;
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
fn apply_provider_manager_action(
    options: &mut Options,
    models: &mut model_runtime::ModelRuntime,
    client: &mut ApiClient,
    state: &mut SessionState,
    registry: &mut ToolRegistry,
    permissions: &mut Permissions,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
    action: tty::provider_manager::ProviderManagerAction,
) -> Result<(config::ProviderCatalog, Option<String>)> {
    use tty::provider_manager::{ProviderManagerAction, ProviderManagerField};
    let selected_provider_id = match &action {
        ProviderManagerAction::Add => {
            let catalog = Settings::provider_catalog(options)?;
            let name = format!("Provider {}", catalog.providers.len() + 1);
            commands::provider_command_with_options(
                &cli_args::GenericArgs {
                    args: vec!["add".to_owned(), name, "anthropic".to_owned()],
                },
                options,
            )?;
            Settings::provider_catalog(options)?
                .providers
                .last()
                .map(|provider| provider.id.clone())
        }
        ProviderManagerAction::Edit {
            provider_id,
            field,
            value,
        } => {
            match field {
                ProviderManagerField::Name => {
                    commands::provider_command_with_options(
                        &cli_args::GenericArgs {
                            args: vec!["rename".to_owned(), provider_id.clone(), value.clone()],
                        },
                        options,
                    )?;
                }
                ProviderManagerField::BaseUrl => {
                    commands::provider_command_with_options(
                        &cli_args::GenericArgs {
                            args: vec![
                                "set".to_owned(),
                                provider_id.clone(),
                                "--base-url".to_owned(),
                                value.clone(),
                            ],
                        },
                        options,
                    )?;
                }
                ProviderManagerField::Model => {
                    commands::provider_command_with_options(
                        &cli_args::GenericArgs {
                            args: vec![
                                "set".to_owned(),
                                provider_id.clone(),
                                "--model".to_owned(),
                                value.clone(),
                            ],
                        },
                        options,
                    )?;
                }
                ProviderManagerField::ApiKey => {
                    persist_provider_api_key(options, provider_id, value)?;
                }
            }
            Some(provider_id.clone())
        }
        ProviderManagerAction::EditType {
            provider_id,
            format,
        } => {
            commands::provider_command_with_options(
                &cli_args::GenericArgs {
                    args: vec![
                        "set".to_owned(),
                        provider_id.clone(),
                        "--format".to_owned(),
                        format.clone(),
                    ],
                },
                options,
            )?;
            Some(provider_id.clone())
        }
        ProviderManagerAction::Delete { provider_id } => {
            commands::provider_command_with_options(
                &cli_args::GenericArgs {
                    args: vec!["remove".to_owned(), provider_id.clone()],
                },
                options,
            )?;
            None
        }
    };
    let catalog = Settings::provider_catalog(options)?;
    let settings = Settings::load_for_interactive(options)?;
    let mut candidate = match settings.provider {
        Some(kind) => ApiClient::new_for_provider(settings, kind)?,
        None => ApiClient::new(settings)?,
    }
    .with_fast_mode(Some(persisted_fast_mode_intent()));
    candidate.enable_oauth_refresh();
    let mut next_models =
        model_runtime::ModelRuntime::new(options, &candidate.settings_snapshot())?;
    next_models.reconcile_client(options, &mut candidate)?;
    candidate.warm_deployment_limits(&candidate.model());
    registry.fallback_policy = next_models.fallback_policy(options);
    *client = candidate;
    *models = next_models;
    registry.effort = models.request_effort();
    if let Some(session) = state.session.as_ref() {
        client.set_session_id(session.id.clone());
    }
    install_child_runner(
        registry,
        client,
        permissions,
        state,
        shutdown,
        queue,
        models,
    )?;
    Ok((catalog, selected_provider_id))
}

fn handle_action(
    action: slash::Action,
    options: &mut Options,
    models: &mut model_runtime::ModelRuntime,
    client: &mut ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &mut Permissions,
    shutdown: &lifecycle::ShutdownController,
    plugin_dirs: &[std::path::PathBuf],
    queue: &TurnQueue,
) -> Result<()> {
    // Publish the restrictive policy before any handler work, but branch on
    // whether this command actually changed the mode, not the new mode.
    let entering_plan =
        matches!(&action, slash::Action::Plan(_)) && enter_plan_for_action(registry, permissions);
    // A reload raised by an earlier dispatch (the TUI's, or a print run in the
    // same process) is consumed before this action, so an action that reuses
    // the pool — `/permissions`, a child spawn — never sees the stale one. The
    // reload this action itself raises is consumed after the `match` below.
    refresh_after_plugin_reload(
        registry,
        client,
        permissions,
        state,
        shutdown,
        queue,
        options,
        plugin_dirs,
        models,
    );
    commands::refresh_model_selection(|| {
        install_child_runner(
            registry,
            client,
            permissions,
            state,
            shutdown,
            queue,
            models,
        )
    })?;
    let result = match action {
        slash::Action::SetModel(model) => {
            if let Some(notice) = models.apply_model_name(options, client, &model)? {
                println!("{notice}");
            }
            // `/model` rebuilds the client, so re-run the same bounded
            // deployment discovery startup performs for the newly selected id.
            client.warm_deployment_limits(&client.model());
            if let Some(session) = state.session.as_ref() {
                client.set_session_id(session.id.clone());
            }
            registry.effort = models.request_effort();
            install_child_runner(
                registry,
                client,
                permissions,
                state,
                shutdown,
                queue,
                models,
            )?;
            Ok(())
        }
        slash::Action::Resume(None) => {
            let locator = state
                .locator
                .as_ref()
                .context("session persistence is disabled")?;
            let sessions = locator.list()?;
            if sessions.is_empty() {
                println!("No Rust-native sessions found.");
            } else {
                println!("Rust-native sessions:");
                for session in sessions {
                    println!(
                        "  {}  updated_at={}  {}  entries={}{}{}",
                        session.id,
                        session.updated_at,
                        session.name.as_deref().unwrap_or("(unnamed)"),
                        session.transcript_entry_count,
                        if session.has_compact_boundary {
                            "  compacted"
                        } else {
                            ""
                        },
                        session
                            .tag
                            .as_deref()
                            .map(|tag| format!("  #{tag}"))
                            .unwrap_or_default()
                    );
                }
                println!("Use `/resume SESSION_ID` to restore one.");
            }
            Ok(())
        }
        slash::Action::Resume(Some(id)) => {
            let locator = state
                .locator
                .as_ref()
                .context("session persistence is disabled")?;
            let mut session = match locator.load(&id) {
                Ok(session) => session,
                Err(_) => {
                    let matches = locator.search(&id)?;
                    match matches.as_slice() {
                        [] => {
                            // The picker also lists legacy JSONL rows; the
                            // same id must therefore import from the legacy
                            // store rather than dead-ending here. A failed
                            // import keeps the textual handler's answer.
                            let cwd = std::env::current_dir()?;
                            match resume_from_legacy(locator, &cwd, &id) {
                                Ok(session) => {
                                    println!("Matched session: {}", session.id);
                                    session
                                }
                                Err(_) => {
                                    println!("No Rust-native or legacy session matched: {id}");
                                    return Ok(());
                                }
                            }
                        }
                        [session] => {
                            println!("Matched session: {}", session.id);
                            session.clone()
                        }
                        many => {
                            println!("Multiple Rust-native sessions matched: {id}");
                            for session in many {
                                println!(
                                    "  {}  updated_at={}  {}{}",
                                    session.id,
                                    session.updated_at,
                                    session.name.as_deref().unwrap_or("(unnamed)"),
                                    session
                                        .metadata
                                        .tag
                                        .as_deref()
                                        .map(|tag| format!("  #{tag}"))
                                        .unwrap_or_default()
                                );
                            }
                            println!("Use an exact session ID to resume one.");
                            return Ok(());
                        }
                    }
                }
            };
            // Legacy `/resume` goes through `loadConversationForResume`, so an
            // interrupted turn is filtered and closed with the synthetic
            // sentinel here too (`conversationRecovery.ts:164-252`).
            let interruption = session.prepare_for_resume();
            // Legacy `restoreSkillStateFromMessages`
            // (`src/utils/conversationRecovery.ts:382-403`): a transcript that
            // already carries a `skill_listing` attachment must not re-announce
            // the whole list on resume. The projection was ported, but nothing
            // consumed its latch until this call.
            if session::restore_skill_state_from_entries(&session.transcript).suppress_skill_listing
            {
                attachments::suppress_process_skill_listing();
            }
            // Worktree half of `processResumedConversation`
            // (`sessionRestore.ts:474-479`): re-enter the worktree the target
            // session last recorded, or record that it is gone. A mid-session
            // `/resume` has no fresh `--worktree` record, so `fresh` is `None`.
            //
            // `exitRestoredWorktree` (`src/utils/sessionRestore.ts:380-400`,
            // called from `REPL.tsx:1909-1911` immediately before
            // `restoreWorktreeForResume`) runs FIRST: it drops the previous
            // session's record and chdirs back to that record's `originalCwd`.
            // Without it, resuming worktree B → non-worktree C leaves the
            // process inside B while the transcript claims C, and resuming
            // B → worktree D cannot switch at all because the restore's
            // "already inside a worktree" guard refuses. The chdir is best
            // effort: legacy stays put when the original directory is gone and
            // lets the following restore decide.
            if let Some(previous) = registry.local.worktree_session().cloned() {
                registry.local.clear_worktree_session();
                let original = std::path::PathBuf::from(&previous.original_cwd);
                if std::env::set_current_dir(&original).is_ok()
                    && let Ok(cwd) = std::env::current_dir()
                {
                    registry.hooks.set_session_cwd(cwd.clone());
                    registry.local.workspace_mut().switch_root(&cwd)?;
                }
            }
            if let Ok(cwd) = std::env::current_dir() {
                let _ = session.restore_worktree_for_resume(None, &cwd, |path| {
                    std::env::set_current_dir(path)
                });
            }
            // Legacy's auto-resume consumer (`src/cli/print.ts:1169-1192`),
            // replayed on the `/resume` path: the taken prompt goes back on the
            // queue so the model sees it exactly once, ahead of whatever the
            // user types next. Gated on `CLAUDE_CODE_RESUME_INTERRUPTED_TURN`,
            // like legacy; with the gate off the prompt stays in the
            // transcript.
            //
            // The queue still belongs to the conversation being replaced, so
            // drop it before the resumed prompt is re-queued: stale commands
            // must never leak into the restored session.
            end_queue_audit_session(queue);
            if cli_args::resume_interrupted_turn_enabled()
                && let Some(prompt) = session.take_interrupted_prompt(interruption)
            {
                if !matches!(
                    queue.try_enqueue_user_prompt(&prompt.content),
                    command_queue::PromptEnqueueOutcome::Enqueued(_)
                ) {
                    if options.print {
                        println!("Resumed prompt was not queued (queue full or duplicate).");
                    } else {
                        print_tui_system_message(
                            "Resumed prompt was not queued (queue full or duplicate).",
                        );
                    }
                }
            }
            let mut restored_messages = session.messages.clone();
            let cancel = api::CancellationToken::from_shutdown(&shutdown.cancellation_token());
            configure_session_prompt(
                options,
                client,
                registry,
                &mut restored_messages,
                Some(&mut session),
                plugin_dirs,
                &cancel,
            )?;
            let history = session.replay_history_for_provider(client.api_format())?;
            *messages = restored_messages;
            // Mid-session resume swaps the conversation — legacy's
            // `STATE.sessionId` is replaced here too (`state.ts:476` via the
            // resume path), so `metadata.user_id.session_id` follows.
            api::set_process_session_id(&session.id);
            rebind_mcp_results(registry, tool_result_budget_dir());
            state.session = Some(session);
            bind_queue_audit(queue, state);
            install_file_history(
                registry,
                state,
                &client.settings_snapshot().state_dir,
                session_is_non_interactive(options, io::stdout().is_terminal()),
            );
            registry.history = history;
            // The batches recorded for the conversation being replaced do not
            // describe the resumed transcript, and they are aligned to human
            // turns rather than to message ids. Drop them so the reminder
            // counters start from "nothing recorded", as they do on a fresh
            // process, instead of splicing old tags onto new turns.
            registry.turn_history.clear();
            registry
                .instructions_tracker
                .reset_eager(agents::InstructionsLoadReason::SessionStart);
            if let Some(session) = state.session.as_ref() {
                client.set_session_id(session.id.clone());
                registry.hooks.set_session_id(session.id.clone());
                registry.local.set_session_id(session.id.clone());
                registry
                    .local
                    .skill_sources_mut()
                    .set_session_id(Some(session.id.clone()));
                // `restoreWorktreeSession` / `exitRestoredWorktree`
                // (`src/utils/sessionRestore.ts:359,380-400`): the tool-level
                // record follows the transcript just swapped in. The restore
                // above already chdir'd when the target has a live worktree, so
                // a `/resume` into a plain session must DROP the previous
                // session's record — otherwise `ExitWorktree` would operate on a
                // worktree the current transcript does not own.
                match session::PersistedWorktreeSession::from_transcript_value(
                    session.metadata.worktree_state.as_ref(),
                ) {
                    Some(record) => registry
                        .local
                        .set_worktree_session(tools::WorktreeSession::from_persisted(&record)),
                    None => registry.local.clear_worktree_session(),
                }
                // `copyPlanForResume` (`plans.ts:164`): a transcript that
                // recorded a slug selects its existing plan file; a session with
                // no recorded slug gets a fresh generated word slug, exactly
                // legacy's lazy `getPlanSlug()`.
                let plan_slug = {
                    let plans_directory =
                        registry.local.plan_state().plans_directory().to_path_buf();
                    let remote_environment = plans::is_remote_environment(
                        std::env::var("CLAUDE_CODE_ENVIRONMENT_KIND")
                            .ok()
                            .as_deref(),
                    );
                    plan_file::resolve_plan_for_session(
                        &plans_directory,
                        session.metadata.plan_slug.as_deref(),
                        &session.transcript,
                        remote_environment,
                        &mut words::SystemRng,
                    )
                    .slug
                };
                registry
                    .local
                    .plan_state_mut()
                    .set_plan_slug(Some(plan_slug));
            }
            // The mid-session `/resume` half of the startup restore: the
            // conversation just swapped in, and the process is still running
            // the previous session's client/effort/thinking. Here the runtime
            // is already built, so instead of seeding `options` for a future
            // `ModelRuntime` we switch the LIVE client and registry to the
            // resumed values.
            //
            // `apply_agent_model`, not `apply_model_name`: the latter persists
            // the pick to the user settings file (`ModelRuntime::apply` writes
            // `model` there), which a resume of someone else's transcript must
            // not do. The saved id is already the resolved wire model the
            // session ran on, so a direct switch is correct here.
            if let Some(resumed) = state.session.as_ref()
                && let Some(model) = resumed
                    .metadata
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
            {
                if let Err(error) = models.apply_agent_model(client, model.to_owned()) {
                    // A model the current provider cannot serve must not abort
                    // the resume; the rest of the session still loads. Report
                    // it so the divergence is visible rather than silent.
                    eprintln!(
                        "codeness: resumed session requested model {model}, which could not be applied: {error}"
                    );
                } else {
                    options.model = Some(model.to_owned());
                    registry.effort = models.request_effort();
                    client.clear_effort_rejections();
                    client.warm_deployment_limits(&client.model());
                }
            }
            if let Some(resumed) = state.session.as_ref() {
                // The resume is the moment the saved effort/thinking takes
                // effect. `set_effort_level` would WRITE the user settings
                // file, so seed the session-only preference through the same
                // non-persisting path and read the resolved level back.
                //
                // Unlike the startup path, this does not defer to an existing
                // `options.effort`: a MID-SESSION `/resume <id>` is itself the
                // explicit instruction to adopt that session, and `options`
                // may already hold the previous session's restored level. The
                // model switch above follows the same rule.
                if let Some(level) = resumed
                    .metadata
                    .effort_level
                    .as_deref()
                    .and_then(|level| cli_args::cli_effort_level(level.trim()))
                    && level != "auto"
                {
                    models.apply_session_effort(options, Some(level));
                    registry.effort = models.request_effort();
                } else {
                    // The resumed session saved no level (or `auto`), which is
                    // an explicit "provider default" preference. The process is
                    // still carrying the PREVIOUS session's level, so without
                    // this arm a mid-session `/resume` inherits an effort the
                    // resumed transcript never ran with. Session-only: this
                    // must not write the user's settings file.
                    models.apply_session_effort(options, None);
                    registry.effort = models.request_effort();
                }
                if let Some(mode) = resumed
                    .metadata
                    .thinking_mode
                    .as_deref()
                    .filter(|mode| matches!(*mode, "enabled" | "adaptive" | "disabled"))
                {
                    registry.thinking_mode = Some(mode.to_owned());
                    registry.thinking_budget_tokens = resumed.metadata.thinking_budget_tokens;
                }
            }
            install_child_runner(
                registry,
                client,
                permissions,
                state,
                shutdown,
                queue,
                models,
            )?;
            emit_loaded_instructions(registry, state, &cancel)?;
            if !options.print && tty::interactive_terminal_available() {
                if let Some(session) = &state.session {
                    tty::restore_transcript(session);
                }
            }
            println!("Resumed session: {id}");
            Ok(())
        }
        slash::Action::Branch(argument) => {
            let locator = state
                .locator
                .as_ref()
                .context("session persistence is disabled")?;
            let source = state
                .session
                .as_ref()
                .context("no active session to branch")?
                .clone();
            let original_id = source.id.clone();
            let custom_title = if argument.trim().is_empty() {
                None
            } else {
                commands::validate_session_name(argument.trim())?;
                Some(argument.trim())
            };
            let fork = locator.fork_for_branch(&source, None, custom_title)?;
            // `copyPlanForFork` (`plans.ts:239-264`): the branch gets its own
            // plan file, copied from the one the source was writing, so the two
            // sessions cannot clobber a shared file. The source slug is the
            // live plan state, or the slug the source transcript recorded.
            {
                let plans_directory = registry.local.plan_state().plans_directory().to_path_buf();
                let source_slug = registry.local.plan_state().plan_slug().map(str::to_owned);
                let forked_plan = plan_file::plan_for_fork(
                    &plans_directory,
                    source_slug.as_deref(),
                    &source.transcript,
                    &mut words::SystemRng,
                );
                registry
                    .local
                    .plan_state_mut()
                    .set_plan_slug(Some(forked_plan.slug));
            }
            let history = fork
                .session
                .replay_history_for_provider(client.api_format())?;
            // A branch is a new lineage: queued work from the source session
            // must not run against the fork's transcript. Reset only once the
            // fork's history is safely resolved, so a replay failure leaves the
            // source session's queue intact.
            end_queue_audit_session(queue);
            *messages = fork.session.messages.clone();
            registry.history = history;
            // Legacy success message (`branch.ts:275-277`): the quoted title is
            // the *argument* title only, and the resume hint is byte-exact.
            let title_info = custom_title
                .map(|title| format!(" \"{title}\""))
                .unwrap_or_default();
            // Branching starts a new lineage — same rebind rule as resume
            // (`state.ts:476`); legacy replaces STATE.sessionId on branch too.
            // BEFORE the move into `state.session`, which owns it afterwards.
            api::set_process_session_id(&fork.session.id);
            rebind_mcp_results(registry, tool_result_budget_dir());
            state.session = Some(fork.session);
            bind_queue_audit(queue, state);
            // `REPL.tsx:1918-1923`: the `'fork'` resume arm re-saves the
            // process's live worktree after `clearSessionMetadata` wiped it,
            // because `forkLog` carries no `worktreeSession` (`:1905`) — "same
            // re-persist as /clear". `fork_for_branch` already dropped the
            // inherited record, so this is a re-stamp, never an inheritance.
            if let Some(branch) = state.session.as_mut() {
                carry_worktree_state(&source, branch);
            }
            state.save()?;
            install_file_history(
                registry,
                state,
                &client.settings_snapshot().state_dir,
                session_is_non_interactive(options, io::stdout().is_terminal()),
            );
            println!(
                "Branched conversation{title_info}. You are now in the branch.\nTo resume the original: claude -r {original_id}"
            );
            Ok(())
        }
        slash::Action::Export(argument) => {
            let session = state
                .session
                .as_ref()
                .context("session persistence is disabled")?;
            let path = commands::export_session_to_file(
                session,
                (!argument.is_empty()).then_some(argument.as_str()),
            )?;
            println!("Conversation exported to: {}", path.display());
            Ok(())
        }
        slash::Action::Rename(argument) => {
            let session = state
                .session
                .as_mut()
                .context("session persistence is disabled")?;
            let name = if argument.trim().is_empty() {
                commands::suggest_session_name(session)
                    .context("could not generate a name: no conversation context yet")?
            } else {
                argument.trim().to_owned()
            };
            commands::validate_session_name(&name)?;
            session.name = Some(name.clone());
            session.touch();
            state.save()?;
            println!("Session renamed to: {name}");
            Ok(())
        }
        slash::Action::Copy(argument) => {
            let session = state
                .session
                .as_ref()
                .context("session persistence is disabled")?;
            let message = match commands::copy_session_response(session, &argument) {
                Ok(message) => message,
                Err(error) => format!("{error:#}"),
            };
            if options.print {
                println!("{message}");
            } else {
                print_tui_system_message(&message);
            }
            Ok(())
        }
        slash::Action::Provider(argument) => {
            let args = if argument.trim().is_empty() {
                Vec::new()
            } else {
                argument
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let args = cli_args::GenericArgs { args };
            if let [verb, selector] = args.args.as_slice()
                && verb == "use"
            {
                models.check_provider_fallback(options, selector)?;
            }
            commands::provider_command_with_options(&args, options)?;
            if args.args.first().map(String::as_str) == Some("use") {
                // `/provider use` runs inside the interactive repair surface.
                // A compatible profile without a model is a valid intermediate
                // state: reload it, then let the model picker configure its
                // deployment. Headless entry points retain strict `Settings::load`.
                let settings = Settings::load_for_interactive(options)?;
                let mut candidate = match settings.provider {
                    Some(kind) => ApiClient::new_for_provider(settings, kind)?,
                    None => ApiClient::new(settings)?,
                }
                // Same persisted intent as the `run()` client above
                // (`with_fast_mode(Some(persisted_fast_mode))`,
                // `persisted_fast_mode_intent()`); a provider swap rebuilds
                // the main client and must not lose the wire-level intent.
                .with_fast_mode(Some(persisted_fast_mode_intent()));
                candidate.enable_oauth_refresh();
                let mut next_models =
                    model_runtime::ModelRuntime::new(options, &candidate.settings_snapshot())?;
                next_models.reconcile_client(options, &mut candidate)?;
                candidate.warm_deployment_limits(&candidate.model());
                registry.fallback_policy = next_models.fallback_policy(options);
                *client = candidate;
                *models = next_models;
                if let Some(session) = state.session.as_ref() {
                    client.set_session_id(session.id.clone());
                }
                install_child_runner(
                    registry,
                    client,
                    permissions,
                    state,
                    shutdown,
                    queue,
                    models,
                )?;
            }
            Ok(())
        }
        slash::Action::Status => {
            println!("{}", status_report(state)?);
            Ok(())
        }
        slash::Action::Context => {
            let data = context_breakdown_panel(
                options,
                client,
                registry,
                permissions,
                state,
                messages,
                plugin_dirs,
            )?;
            // Interactive `/context` is `context.tsx`'s `ContextVisualization`
            // (a colored grid + legend + detail blocks), not the headless
            // Markdown table. The table belongs to `-p`/`stream-json` only.
            if !options.print {
                let width = crossterm::terminal::size()
                    .map(|(width, _)| width)
                    .unwrap_or(80);
                let theme = crate::tty::theme::Theme::from_settings();
                // The ratatui frontend bypasses Action::Context and asks for
                // `InteractiveRequest::LoadContext` instead, because it must
                // clear its own frame before committing the panel. Other
                // interactive hosts keep the legacy direct-print arm.
                println!(
                    "{}",
                    crate::tty::context_panel::render_ansi(&data, width, &theme)
                );
                return Ok(());
            }
            // Legacy's headless `/context` puts the whole markdown report in one
            // `result` (with an assistant echo of it), not three bare lines.
            let text = context_breakdown_render(&data);
            if options.print && options.output_format == OutputFormat::StreamJson {
                emit_local_slash_answer(writer, state, options.output_format, &text, Some(&text), 2)
            } else {
                println!("{text}");
                Ok(())
            }
        }
        slash::Action::Diff => {
            println!("{}", commands::git_diff_text(&std::env::current_dir()?)?);
            Ok(())
        }
        slash::Action::Plan(argument) => {
            let plan_state = registry.local.plan_state();
            match plan_file::request(plan_state, entering_plan, &argument) {
                plan_file::PlanRequest::Open { .. } => {
                    match plan_file::open_in_editor(plan_state) {
                        plan_file::OpenOutcome::NoPlan { .. } => {
                            if options.print {
                                println!("Already in plan mode. No plan written yet.");
                            } else {
                                print_tui_system_message(
                                    "Already in plan mode. No plan written yet.",
                                );
                            }
                        }
                        plan_file::OpenOutcome::Opened { path } => {
                            if options.print {
                                println!("Opened plan in editor: {}", path.display());
                            } else {
                                print_tui_system_message(&format!(
                                    "Opened plan in editor: {}",
                                    path.display()
                                ));
                            }
                        }
                        plan_file::OpenOutcome::Failed { message, .. } => {
                            if options.print {
                                println!("Failed to open plan in editor: {message}");
                            } else {
                                print_tui_system_message(&format!(
                                    "Failed to open plan in editor: {message}"
                                ));
                            }
                        }
                    }
                }
                // `plan.tsx:83-90`: a description typed with `/plan` calls
                // `onDone('Enabled plan mode', { shouldQuery: true })`, so the
                // description becomes the next prompt. Queue it instead of
                // asking the user to retype it.
                plan_file::PlanRequest::Enable { query } => {
                    if options.print {
                        println!("Enabled plan mode");
                    } else {
                        print_tui_system_message("Enabled plan mode");
                    }
                    if query {
                        if registry.live_controls.is_some() {
                            queue.enqueue_plan_description(&argument);
                        } else if !matches!(
                            queue.try_enqueue_user_prompt(&argument),
                            command_queue::PromptEnqueueOutcome::Enqueued(_)
                        ) {
                            if options.print {
                                println!(
                                    "Plan description was not queued (queue full or duplicate)."
                                );
                            } else {
                                print_tui_system_message(
                                    "Plan description was not queued (queue full or duplicate).",
                                );
                            }
                        }
                    }
                }
                request => {
                    for line in plan_file::text_lines(&request) {
                        println!("{line}");
                    }
                }
            }
            Ok(())
        }
        slash::Action::Files => {
            // Legacy's `/files` reads the live `readFileState` cache
            // (`src/commands/files/files.ts:11`), not conversation history.
            // Fold in what the file tools recorded in `Workspace` since the
            // last merge first: `ask_rich` performs the same merge before a
            // turn starts (`main.rs:12346`), so without this a file read by
            // the turn that just finished would still be missing here.
            registry
                .read_file_state
                .merge_read_snapshots(registry.local.workspace().read_snapshots(), cfg!(windows));
            println!(
                "{}",
                commands::files_text(&registry.read_file_state, &std::env::current_dir()?)
            );
            Ok(())
        }
        slash::Action::Cost => {
            let text = cost_report(state, messages, &registry.history);
            if options.print && options.output_format == OutputFormat::StreamJson {
                emit_local_slash_answer(writer, state, options.output_format, &text, Some(&text), 2)
            } else if options.print {
                println!("{text}");
                Ok(())
            } else {
                // Legacy's local-command transcript renders every answer under
                // the `  ⎿  ` gutter with an indented body and a blank row
                // before the prompt returns; the plain answer above is the
                // `-p` text shape, not the TUI one.
                print_tui_system_message(&text);
                Ok(())
            }
        }
        slash::Action::Doctor => commands::doctor_details(),
        // Print mode has no pane: the same snapshot the TUI would show is
        // printed, newest first, so `-p` and the interactive command agree.
        slash::Action::Logs => {
            let entries = crate::error_log::in_memory_errors();
            if entries.is_empty() {
                println!("No log entries in this session.");
            } else {
                for entry in entries.iter().rev() {
                    println!("{}\t{}", entry.timestamp, entry.display_error());
                }
            }
            Ok(())
        }
        slash::Action::Agents => {
            crate::agents::command(&cli_args::GenericArgs { args: Vec::new() })
        }
        slash::Action::Memory => {
            println!("{}", commands::memory_text(&std::env::current_dir()?));
            Ok(())
        }
        slash::Action::SessionMemory(argument) => {
            let session_id = state
                .session
                .as_ref()
                .map(|session| session.id.as_str())
                .context("session persistence is disabled")?;
            if argument == "extract" {
                let cwd = std::env::current_dir()?;
                let config_home = registry.local.config_home()?;
                let context = session_memory::ExtractionContext {
                    query_source: "repl_main_thread",
                    gate_enabled: true,
                    remote_config: session_memory::SessionMemoryConfigPatch::default(),
                    config_home: &config_home,
                    project_dir: &cwd,
                    session_id,
                    current_token_count: compact::estimate_rich_messages_tokens(&registry.history),
                    now_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|value| value.as_millis() as u64)
                        .unwrap_or_default(),
                };
                let request =
                    session_memory::prepare_manual_extraction(&context, registry.history.len())
                        .map_err(|failure| {
                            anyhow::anyhow!(failure.error.unwrap_or_else(|| {
                                "session memory extraction could not start".into()
                            }))
                        })?;
                let memory_path = request.memory_path.clone();
                let child = agents::SubagentRequest {
                    agent_id: format!("session-memory-{session_id}"),
                    session_id: session_id.to_owned(),
                    parent_tool_use_id: None,
                    agent_type: "session-memory".into(),
                    system_prompt: "Update only the supplied session-memory file.".into(),
                    initial_instructions: agents::SubagentInitialInstructions::Load,
                    builtin_identity: None,
                    model_from_agent_selector: false,
                    prompt: request.prompt,
                    tools: vec!["Edit".into()],
                    model: None,
                    model_tier: None,
                    effort: None,
                    permission_mode: Some("acceptEdits".into()),
                    max_turns: Some(8),
                    cwd,
                    additional_contexts: Vec::new(),
                    initial_user_message: None,
                    is_async: false,
                    background: false,
                    parent_advertised_tools: Some(vec!["Edit".into()]),
                    critical_system_reminder: None,
                };
                let outcome = registry.local.run_subagent_request(&child)?;
                println!(
                    "Session memory updated at {memory_path} ({} tool calls)",
                    outcome.total_tool_use_count
                );
                return Ok(());
            }
            let content =
                session_memory::read_session_memory_content(&std::env::current_dir()?, session_id)?
                    .unwrap_or_else(|| "No session memory has been extracted yet.".to_owned());
            match argument.as_str() {
                "show" => println!("{content}"),
                "path" => println!(
                    "{}",
                    session_memory::session_memory_path(&std::env::current_dir()?, session_id)
                        .display()
                ),
                other => bail!("usage: /memory [show|path|extract] (unknown option {other})"),
            }
            Ok(())
        }
        slash::Action::Hooks => {
            println!("{}", commands::hooks_text(&std::env::current_dir()?)?);
            Ok(())
        }
        slash::Action::Config(argument) => {
            let args = if argument.trim().is_empty() {
                Vec::new()
            } else {
                argument.split_whitespace().map(str::to_owned).collect()
            };
            commands::config_command(&cli_args::GenericArgs { args })
        }
        slash::Action::Skills => {
            let project = std::env::current_dir()?;
            println!(
                "{}",
                command_registry::skill_listing_with_plugins(&project, plugin_dirs)
            );
            Ok(())
        }
        slash::Action::Compact(instructions) => {
            let original = state
                .session
                .as_ref()
                .context("session persistence is disabled")?
                .clone();
            // The session owns the legacy "summarize everything before the latest
            // completed user turn" rule; keep one implementation.
            let prefix_count = match original.compact_prefix_count() {
                Ok(count) => count,
                Err(_error) => {
                    // Headless legacy catches the empty-conversation refusal and
                    // reports it exactly as probed 2026-11-24: the sentence is an
                    // assistant message, the `result` text is empty, rc 0 (text
                    // mode prints the bare newline of that empty result).
                    if options.print {
                        return emit_local_slash_answer(
                            writer,
                            state,
                            options.output_format,
                            "",
                            Some("Error: No messages to compact"),
                            2,
                        );
                    }
                    print_tui_system_message("Error: No messages to compact");
                    return Ok(());
                }
            };
            let system_count = original
                .messages
                .iter()
                .take_while(|message| message.role == "system")
                .count();
            let transcript = compact_transcript(&original, prefix_count)?;
            let cancel = api::CancellationToken::from_shutdown(&shutdown.cancellation_token());
            // `PreCompact` runs before the summarization request so a hook can
            // refuse a compaction it does not want (legacy blocks the same way).
            match run_lifecycle_hook(
                registry,
                HookEvent::PreCompact,
                serde_json::json!({
                    "event": "PreCompact",
                    "trigger": "manual",
                    "session_id": original.id,
                    "messages_to_summarize": prefix_count - system_count,
                }),
                &cancel,
            )? {
                HookOutcome::Block { reason } => bail!("pre-compact hook blocked: {reason}"),
                HookOutcome::Diagnostic { message } => {
                    eprintln!("codeness: pre-compact hook: {message}");
                }
                HookOutcome::Allow | HookOutcome::Modified { .. } => {}
            }
            let summary = request_compact_summary(client, &transcript, &instructions, &cancel)?;
            let transcript_path = session_transcript_path(state, &original.id);
            let mut compacted = original.clone();
            compacted.compact_with_boundary(
                prefix_count,
                &summary,
                session::CompactTrigger::Manual,
                registry.last_input_tokens.unwrap_or(0),
                false,
                transcript_path.as_deref(),
                false,
                None,
                tool_discovery::session_discovered(&original)
                    .into_iter()
                    .collect(),
            )?;
            let updated_messages = compacted.messages.clone();
            let updated_history = compacted.replay_history_for_provider(client.api_format())?;
            state.session = Some(compacted);
            if let Err(error) = state.save() {
                state.session = Some(original);
                return Err(error);
            }
            *messages = updated_messages;
            registry.history = updated_history;
            refresh_prompt_context(
                options,
                client,
                registry,
                state,
                plugin_dirs,
                &cancel,
                Some(agents::InstructionsLoadReason::Compact),
            )?;
            match run_lifecycle_hook(
                registry,
                HookEvent::PostCompact,
                serde_json::json!({
                    "event": "PostCompact",
                    "trigger": "manual",
                    "session_id": state.runtime_id(),
                    "messages_summarized": prefix_count - system_count,
                }),
                &cancel,
            )? {
                HookOutcome::Block { reason } => bail!("post-compact hook blocked: {reason}"),
                HookOutcome::Diagnostic { message } => {
                    eprintln!("codeness: post-compact hook: {message}");
                }
                HookOutcome::Allow | HookOutcome::Modified { .. } => {}
            }
            let text = format!(
                "Compacted conversation: summarized {} messages; retained {}.",
                prefix_count - system_count,
                messages.len()
            );
            if options.print && options.output_format == OutputFormat::StreamJson {
                emit_local_slash_answer(writer, state, options.output_format, &text, None, 2)
            } else {
                println!("{text}");
                Ok(())
            }
        }
        slash::Action::Effort(argument) => {
            let argument = argument.trim();
            const USAGE: &str = "Usage: /effort [none|low|medium|high|xhigh|max|auto|status]\nUse /effort status to see the active setting and reported token usage for the last response and its tool rounds. With auto, the provider chooses the level.";
            let lower = argument.to_ascii_lowercase();
            let env = model_runtime::EffortEnv::from_env();
            let describe = |registry: &ToolRegistry| {
                let wire = session_effort_report(client, registry).description();
                match &env {
                    Some(env) => format!(
                        "CLAUDE_CODE_EFFORT_LEVEL={} controls this session.\n{wire}",
                        env.label()
                    ),
                    None => wire,
                }
            };
            match lower.as_str() {
                "help" | "-h" | "--help" => println!("{USAGE}"),
                "" | "current" | "status" => println!(
                    "Effort setting: {} (session preference).\n{}\n{}",
                    models.app_effort_level().as_deref().unwrap_or("auto"),
                    describe(registry),
                    registry
                        .prompt_usage
                        .status(tokens::ReportedOutputUsage::from_usage(
                            registry.last_usage.as_ref()
                        ))
                ),
                "auto" | "unset" => {
                    models.set_effort_level(options, None)?;
                    registry.effort = models.request_effort();
                    // An explicit effort change revokes a cached gateway
                    // rejection so `status` and the next request agree.
                    client.clear_effort_rejections();
                    if env.is_some() {
                        println!("Cleared the session effort setting. {}", describe(registry));
                    } else {
                        println!("Effort level set to auto. {}", describe(registry));
                    }
                }
                "none" | "low" | "medium" | "high" | "xhigh" | "max" => {
                    let saved = models.set_effort_level(options, Some(&lower))?;
                    registry.effort = models.request_effort();
                    registry.rich = true;
                    client.clear_effort_rejections();
                    if env.is_some() {
                        let action = if saved { "Saved" } else { "Session-only" };
                        println!("{action} effort setting: {lower}. {}", describe(registry));
                    } else {
                        let suffix = if saved { "" } else { " (this session only)" };
                        println!(
                            "Set effort level to {lower}{suffix}. {}",
                            describe(registry)
                        );
                    }
                }
                _ => println!(
                    "Invalid argument: {argument}. Valid options are: none, low, medium, high, xhigh, max, auto"
                ),
            }
            Ok(())
        }
        slash::Action::Permissions => {
            // One resolver, one report shape. `codeness permissions`
            // (`commands::permissions_command`) prints the shape AND the per-tool
            // outcome, because `summary()` alone cannot express a name-scoped rule:
            // `{"permissions":{"deny":["Read"]}}` leaves `read: allow` in the shape
            // — the deny is answered at legacy's step 1a, long before the category
            // baseline at step 3 — so the only honest rendering of that rule is
            // `effective_report()`'s `Read: deny` (`permissions.rs:2933`). This arm
            // takes the SAME two calls on the SAME kind of object (`permissions`
            // here is built by the same `tool_permissions` the verb calls), which is
            // what keeps the two surfaces from drifting again.
            //
            // This closes r56-perms' recorded divergence (its
            // `.lane/main-rs.hunk.txt`, deliberately unapplied while no lane owned
            // main.rs) and the drift r58-secfix then widened by adding refused-
            // document reporting to the verb path only. Pinned black-box by
            // `tests/permissions_render_parity_fixture.rs`.
            //
            // NOT legacy parity, and it cannot be: both surfaces are Rust
            // inventions (`permissions` is one of the 9 commands r55c-verbs
            // classified as invented; legacy's interactive `/permissions` opens a
            // TUI dialog and prints no report), so there is no legacy byte string
            // to match here. The target is internal consistency, not parity.
            println!("{}", permissions.summary());
            println!("{}", permissions.effective_report());
            Ok(())
        }
        slash::Action::History(query) => {
            let session = state
                .session
                .as_ref()
                .context("session persistence is disabled")?;
            println!("{}", commands::history_text(session, &query));
            Ok(())
        }
        slash::Action::AddModel(argument) => {
            let args = argument
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            commands::provider_model_command(&cli_args::GenericArgs { args }, true)
        }
        slash::Action::RemoveModel(argument) => {
            let args = argument
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            commands::provider_model_command(&cli_args::GenericArgs { args }, false)
        }
        slash::Action::Tag(argument) => {
            let session = state
                .session
                .as_mut()
                .context("session persistence is disabled")?;
            if argument.trim().is_empty() {
                println!("Usage: /tag <tag-name>");
                return Ok(());
            }
            let added = commands::toggle_session_tag(session, &argument)?;
            state.save()?;
            let tag = argument.trim();
            if added {
                println!("Tagged session with #{tag}");
            } else {
                println!("Removed tag #{tag}");
            }
            Ok(())
        }
        slash::Action::Rewind(argument) => {
            let count = match argument.trim().parse::<usize>() {
                Ok(count) => count,
                Err(_) => {
                    println!("Usage: /rewind <MESSAGE_COUNT>");
                    return Ok(());
                }
            };
            if let Some(session) = state.session.as_ref()
                && count > session.messages.len()
            {
                bail!(
                    "rewind checkpoint {} is beyond the session message count {}",
                    count,
                    session.messages.len()
                );
            }
            // Restore tracked files before truncating the conversation. A
            // missing snapshot is harmless (for example, a session created by
            // an older Rust build); message rewind remains available.
            if let Some(history) = registry.file_history.as_mut() {
                let _ = history.rewind(&format!("message-count-{count}"));
            }
            let session = state
                .session
                .as_mut()
                .context("session persistence is disabled")?;
            session.rewind_to(count)?;
            // Legacy restores the selected message's `permissionMode` before
            // the next prompt runs. Apply it to the policy the turn loop holds
            // so the footer and the next request agree with the saved value.
            if let Some(mode) = session
                .metadata
                .permission_mode
                .as_deref()
                .and_then(permissions::PermissionMode::parse)
            {
                permissions.apply_mode(mode);
            }
            *messages = session.messages.clone();
            registry.history = session.replay_history_for_provider(client.api_format())?;
            // The tag log is aligned to the newest human turns; truncating the
            // history would move those turns under batches recorded for the
            // turns just removed. Reset rather than misattribute.
            registry.turn_history.clear();
            // The usage snapshot described the turns this rewind removed; a
            // stale value makes the next proactive check compact a
            // conversation the user just rewound.
            registry.last_usage = None;
            registry.last_request_overhead_tokens = None;
            registry.last_input_tokens = None;
            state.save()?;
            println!("Rewound session to {count} messages.");
            Ok(())
        }
        // `/insights` owns its model calls, so it prints the `<message>`
        // legacy asks the model to relay instead of entering the turn loop
        // (`insights.ts:3046-3178`).
        slash::Action::Insights => {
            // Legacy `/insights` is `type: 'prompt'`
            // (`src/commands/insights.ts:3040`): it generates the report and
            // returns a prompt asking the model to relay it, so the visible
            // answer is the model reply and a dead provider aborts the command
            // instead of printing a local `file://` path (R2-E).
            //
            // The credential refusal must happen BEFORE `generate`. Legacy's
            // prompt command enters Query, whose first act is the
            // `INVALID_API_KEY_ERROR_MESSAGE` gate — no session scan, no
            // report dir, no HTML write. Measured 2026-11-25 with no credential:
            // rc 1, synthetic assistant + `result: "Not logged in · Please run
            // /login"`, and no `file://` anywhere. Generating first would both
            // reorder the frames and touch `<usage-data>/report.html`, so reuse
            // the same gate `/insights`' prompt siblings already go through.
            if !turn_credentials_present(options, client) {
                return refuse_turn(options, state, "/insights");
            }
            let report = slash::insights::generate(client)?;
            let prompt = format!(
                "The user just ran /insights to generate a usage report analyzing their Claude Code sessions.\n\nHere is what the user sees:\n{report}\n\nNow output the following message exactly:\n\n<message>\n{report}\n\nWant to dig into any section or try one of the suggestions?\n</message>"
            );
            ask_headless_prompt(
                options,
                client,
                messages,
                state,
                writer,
                registry,
                permissions,
                &prompt,
                shutdown,
                queue,
                true,
            )
        }
        slash::Action::Prompt(prompt) => {
            // TUI-SPINNER: legacy refuses the turn before any provider request
            // when no credential legacy recognizes is configured. The TUI has
            // already sampled a spinner verb at submit; returning here means no
            // stream follows, so the animated working state never appears.
            if !turn_credentials_present(options, client) {
                return refuse_turn(options, state, &prompt);
            }
            ask_headless_prompt(
                options,
                client,
                messages,
                state,
                writer,
                registry,
                permissions,
                &prompt,
                shutdown,
                queue,
                prompt.contains(
                    "You are an AI assistant integrated into a git-based version control system",
                ),
            )
        }
        slash::Action::Skill(skill) => {
            let original_definitions = registry.definitions.clone();
            let active: HashSet<String> = registry
                .definitions
                .iter()
                .map(|tool| tool.name.clone())
                .collect();
            let builtins = tools::definitions_for_tools();
            let available: HashSet<String> = active
                .iter()
                .cloned()
                .chain(builtins.iter().map(|tool| tool.name.clone()))
                .collect();
            for rule in &skill.allowed_tools {
                permissions::validate_rule(rule, &available)?;
            }
            // Legacy treats a skill's `allowed-tools` as a *grant*, never as a
            // cap: `SkillTool.ts:779-800` and `loadSkillsDir.ts:385` union the
            // rules into `toolPermissionContext.alwaysAllowRules.command`, and
            // `getTools(permissionContext)` still advertises every enabled tool.
            // So `allowed-tools: Read` makes Read pre-approved; it does not hide
            // or deny Write. The grant also never *widens*: a tool removed by
            // `--tools` is deny-expanded in legacy (`permissionSetup.ts:900-909`)
            // and deny beats an allow rule, so an earlier revision that re-added
            // narrowed built-ins here was wrong in both directions.
            registry.skill_grants =
                (!skill.allowed_tools.is_empty()).then(|| skill.allowed_tools.clone());
            // A skill's `hooks:` frontmatter registers at activation like legacy
            // (`registerSkillHooks.ts:20`); command cwd defaults to the skill's
            // own root when the hook does not set one.
            if let Some(hooks_value) = &skill.hooks {
                match hooks::load_hooks_settings(hooks_value) {
                    Ok(mut skill_hooks) => {
                        if let Some(root) = &skill.skill_root {
                            skill_hooks.map_commands(|_, command| {
                                if command.cwd.is_none() {
                                    command.cwd = Some(root.clone());
                                }
                            });
                        }
                        registry.hooks.extend(&skill_hooks);
                        // Skill hooks are not plugin hooks: keep them in the
                        // base so a later `/reload-plugins` rebuild cannot
                        // drop a skill's own registrations.
                        // The session-scoped store is the other half of the same legacy
                        // registration: `/skill` dispatch already wrote this skill's `hooks:`
                        // block into the process store (`slash::register_skill_session_hooks`,
                        // legacy's `AppState.sessionHooks`), so merge what the store holds
                        // for this session into the runner that actually executes hooks
                        // (`SessionHooks::apply_to`).
                        if let Some(session_id) = registry.hooks.session_id().map(str::to_owned) {
                            hooks::with_session_hooks(|store| {
                                store.apply_to(&session_id, &mut registry.hooks)
                            });
                        }
                        registry.plugin_hook_base.extend(&skill_hooks);
                    }
                    Err(error) => {
                        eprintln!("codeness: invalid hooks in skill {}: {error}", skill.name)
                    }
                }
            }
            let original_rich = registry.rich;
            registry.rich = registry.rich || !registry.definitions.is_empty();
            let outcome = ask(
                client,
                messages,
                state,
                writer,
                registry,
                permissions,
                &skill.prompt,
                shutdown,
                queue,
            );
            registry.skill_grants = None;
            registry.rich = original_rich;
            registry.definitions = original_definitions;
            outcome
        }
        slash::Action::Clear => {
            // `/clear` starts a fresh conversation: queued work (and its audit
            // events) belongs to the conversation being discarded. Reset first
            // so nothing from the old session survives into the new one.
            end_queue_audit_session(queue);
            state.clear_conversation(messages, &mut registry.history)?;
            registry.prompt_usage = Default::default();
            registry.last_usage = None;
            registry.last_request_overhead_tokens = None;
            registry.last_input_tokens = None;
            // The attachment tag log described the conversation just discarded;
            // aligning it against the new one would attach old session tags to
            // the fresh turns' counters.
            registry.turn_history.clear();
            bind_queue_audit(queue, state);
            if state.locator.is_none() {
                bind_session_task_outputs(registry, state)?;
            } else {
                rebind_mcp_results(registry, tool_result_budget_dir());
            }
            install_file_history(
                registry,
                state,
                &client.settings_snapshot().state_dir,
                session_is_non_interactive(options, io::stdout().is_terminal()),
            );
            tty::clear_transcript();
            let cancel = api::CancellationToken::from_shutdown(&shutdown.cancellation_token());
            if let Some(session) = state.session.as_ref() {
                client.set_session_id(session.id.clone());
                registry.hooks.set_session_id(session.id.clone());
                registry.local.set_session_id(session.id.clone());
                registry
                    .local
                    .skill_sources_mut()
                    .set_session_id(Some(session.id.clone()));
                // `/clear` clears the plan slug (`clearPlanSlug`, plans.ts:76);
                // the next access generates a fresh word slug. Generating it
                // here keeps one slug for the whole cleared session.
                let plans_directory = registry.local.plan_state().plans_directory().to_path_buf();
                registry
                    .local
                    .plan_state_mut()
                    .set_plan_slug(Some(plans::unique_plan_slug(
                        &plans_directory,
                        &mut words::SystemRng,
                    )));
            }
            registry.local.skill_sources_mut().invalidate();
            refresh_prompt_context(
                options,
                client,
                registry,
                state,
                plugin_dirs,
                &cancel,
                Some(agents::InstructionsLoadReason::SessionStart),
            )?;
            install_child_runner(
                registry,
                client,
                permissions,
                state,
                shutdown,
                queue,
                models,
            )?;
            if options.print {
                println!("Conversation cleared.");
            } else {
                print_tui_system_message("");
            }
            Ok(())
        }
        slash::Action::Message(message) => {
            let logged_out = message
                .lines()
                .any(|line| line == auth::LOGOUT_COMPLETION_MARKER);
            // A headless print run must never leak a local command's text as a
            // bare stdout line: legacy frames it as an assistant message plus a
            // terminal `result` (probed for `/release-notes` and `/heapdump`).
            if options.print && options.output_format == OutputFormat::StreamJson {
                // An empty message (legacy's `/security-review` expansion
                // failure) has no assistant echo; only the terminal `result: ""`
                // stays on the wire.
                let echo = (!message.is_empty()).then_some(message.as_str());
                emit_local_slash_answer(writer, state, options.output_format, &message, echo, 2)
            } else {
                if options.print {
                    println!("{message}");
                } else if logged_out {
                    print_tui_system_message(&message);
                    // `/logout` deletes the persisted credential but cannot
                    // reach this client directly. Rebuild it from the now-empty
                    // store so the next prompt in this editor cannot keep using
                    // the credential that was just removed.
                    match reload_session_after_logout(options) {
                        Ok((candidate, next_models)) => {
                            *client = candidate;
                            *models = next_models;
                            registry.fallback_policy = models.fallback_policy(options);
                            registry.effort = models.request_effort();
                            if let Some(session) = state.session.as_ref() {
                                client.set_session_id(session.id.clone());
                            }
                            if let Err(error) = install_child_runner(
                                registry,
                                client,
                                permissions,
                                state,
                                shutdown,
                                queue,
                                models,
                            ) {
                                println!(
                                    "codeness: logged out, but child agents were not reconfigured: {error:#}"
                                );
                            }
                        }
                        Err(error) => println!(
                            "codeness: logged out, but this session could not drop the prior credential: {error:#}. Restart codeness."
                        ),
                    }
                } else {
                    print_tui_system_message(&message);
                }
                Ok(())
            }
        }
        slash::Action::CommandStderr(message) => {
            // Legacy's prompt-command failure path returns the command input
            // plus a user `<local-command-stderr>` message
            // (`processSlashCommand.tsx:747-758`); the headless stream writes
            // that user frame and then the terminal `result: ""` at rc 0
            // (probed 2026-11-24, `.loop/parity-loop/probes/verify/slash/slash-068`).
            // Text output has no assistant echo and just terminates.
            if options.print && options.output_format == OutputFormat::StreamJson {
                write_local_command_stderr(state, &message)?;
                emit_local_slash_answer(writer, state, options.output_format, "", None, 2)
            } else {
                println!();
                Ok(())
            }
        }
        // `/mcp reconnect <name>` (`reconnectMcpServerImpl`,
        // `src/services/mcp/client.ts:2131-2149`): the legacy messages are
        // `Successfully reconnected to <name>` / `Failed to reconnect to <name>`
        // (`MCPReconnect.tsx:45`, `:61`).
        slash::Action::McpMenu => {
            // Print mode has no viewport: keep the legacy textual listing.
            println!("{}", commands::mcp_slash_text("")?);
            Ok(())
        }
        slash::Action::McpReconnect(name) => {
            let Some(entry) = registry
                .mcp_entries
                .iter()
                .find(|entry| entry.name() == name)
                .cloned()
            else {
                println!("Failed to reconnect to {name}");
                return Ok(());
            };
            let gates = mcp::startup_mcp_gates(options.settings.as_deref());
            let source = mcp::mcp_server_source_kind(&entry);
            if !mcp::mcp_source_allowed(source, &gates)
                || !mcp::is_mcp_server_allowed_by_policy(
                    entry.name(),
                    Some(&entry),
                    &gates.policy,
                )
            {
                mcp::report_policy_blocked(&[entry.name().to_owned()]);
                println!("Failed to reconnect to {name}");
                return Ok(());
            }
            let reconnected = {
                let mut mcp = registry
                    .mcp
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                mcp.reconnect_server(&entry, registry.headers_helper)
            };
            match reconnected {
                Ok(_) => {
                    registry.refresh_mcp_definitions();
                    println!("Successfully reconnected to {name}");
                }
                Err(_) => println!("Failed to reconnect to {name}"),
            }
            Ok(())
        }
        // `/mcp enable|disable [NAME|all]`: legacy writes the config first and
        // then swaps the connection (`useManageMCPConnections.ts:1086-1122`).
        // The write lives in `mcp_toggle_plan_at`; this arm owns the live
        // disconnect/reconnect the registry cannot infer from the file.
        slash::Action::McpToggle { enabling, target } => {
            let project = std::env::current_dir()?;
            let plan = commands::mcp_toggle_plan_at(
                &project,
                if enabling { "enable" } else { "disable" },
                target.as_deref().unwrap_or(""),
            )?;
            let entries = commands::mcp_startup_entries(&project).unwrap_or_default();
            let mcp_policy = mcp::startup_mcp_gates(options.settings.as_deref()).policy;
            for name in &plan.changed {
                if enabling {
                    let entry = registry
                        .mcp_entries
                        .iter()
                        .find(|entry| entry.name() == name)
                        .cloned()
                        .or_else(|| entries.iter().find(|entry| entry.name() == name).cloned());
                    let Some(entry) = entry else {
                        continue;
                    };
                    if !mcp::is_mcp_server_allowed_by_policy(
                        entry.name(),
                        Some(&entry),
                        &mcp_policy,
                    ) {
                        mcp::report_policy_blocked(&[entry.name().to_owned()]);
                        continue;
                    }
                    let mut mcp = registry
                        .mcp
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if mcp
                        .reconnect_server(&entry, registry.headers_helper)
                        .is_ok()
                        && !registry
                            .mcp_entries
                            .iter()
                            .any(|installed| installed.name() == name)
                    {
                        drop(mcp);
                        registry.mcp_entries.push(entry);
                    }
                } else {
                    let transport = registry
                        .mcp_entries
                        .iter()
                        .find(|entry| entry.name() == name)
                        .map(|entry| entry.transport_label().to_owned())
                        .or_else(|| {
                            entries
                                .iter()
                                .find(|entry| entry.name() == name)
                                .map(|entry| entry.transport_label().to_owned())
                        })
                        .unwrap_or_else(|| "unknown".to_owned());
                    {
                        let mut mcp = registry
                            .mcp
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let _ = mcp.disconnect_server(name);
                        mcp.note_disabled(name.clone(), transport);
                    }
                    registry.mcp_entries.retain(|entry| entry.name() != name);
                }
            }
            registry.refresh_mcp_definitions();
            println!("{}", plan.summary);
            Ok(())
        }
        slash::Action::Ide => {
            // Print mode has no viewport: keep the textual IDE listing.
            println!("{}", commands::ide_text("")?);
            Ok(())
        }
        slash::Action::IdeOpen => {
            println!("{}", commands::ide_text("open")?);
            Ok(())
        }
        slash::Action::Login => {
            let mut slash_state = commands::SlashState::resolve(
                &std::env::current_dir()?,
                state.session.as_ref().map(|s| s.id.clone()).as_deref(),
                options.model.clone().as_deref(),
            )?;
            // The print path installs the thread-local runtime; the
            // interactive loop installs it for the whole session. Honour
            // both: `non_interactive` comes from `slash_non_interactive()`
            // on this path, and the dialog itself refuses a pipe.
            slash_state.non_interactive = commands::slash_non_interactive();
            if let Some(home) = commands::slash_config_home() {
                slash_state = slash_state.with_config_home(&home);
            }
            let outcome = commands::run_console_login(&slash_state)?;
            println!("{outcome}");
            // The dialog writes the credential to disk; the live client still
            // holds the empty credential it was built with. Adopt the new
            // session now, or the very next prompt in this editor fails even
            // though `/login` just succeeded.
            if outcome == tty::console_oauth_flow::LOGIN_FINISHED_MSG {
                match reload_session_after_login(options) {
                    Ok((candidate, next_models)) => {
                        *client = candidate;
                        *models = next_models;
                        registry.fallback_policy = models.fallback_policy(options);
                        registry.effort = models.request_effort();
                        if let Some(session) = state.session.as_ref() {
                            client.set_session_id(session.id.clone());
                        }
                        mark_onboarding_complete_if_configured(session_has_credential(client));
                        if let Err(error) = install_child_runner(
                            registry,
                            client,
                            permissions,
                            state,
                            shutdown,
                            queue,
                            models,
                        ) {
                            println!(
                                "codeness: login succeeded, but child agents were not reconfigured: {error:#}"
                            );
                        }
                    }
                    // The login itself is persisted, so restarting recovers.
                    // Do not return an error here: the TUI must keep the editor.
                    Err(error) => println!(
                        "codeness: logged in, but this session could not adopt the new configuration: {error:#}. Restart codeness to use it."
                    ),
                }
            }
            Ok(())
        }
        slash::Action::Quit | slash::Action::NotSlash => Ok(()),
    };
    // `/reload-plugins` bumps the generation INSIDE the `match` above, so the
    // pre-action pass could not see it: without this second pass the rebuilt
    // pool and the fresh plugin hooks were only picked up by the NEXT dispatch,
    // which for a one-shot print run never came.
    refresh_after_plugin_reload(
        registry,
        client,
        permissions,
        state,
        shutdown,
        queue,
        options,
        plugin_dirs,
        models,
    );
    result
}

const MAX_COMPACT_INSTRUCTIONS: usize = 4 * 1024;
/// Input budget for the compaction transcript, in estimated tokens.
///
/// A character cap is the wrong unit: 120k chars of Chinese source is roughly
/// 120k tokens, while 120k chars of English prose is ~30k, so the same constant
/// meant two very different fractions of the summarizer's window. Tokens are
/// what the provider bills and what the model can hold.
const MAX_COMPACT_TRANSCRIPT_TOKENS: usize = 200_000;

/// Input-side token count of one provider turn. Each provider names the field
/// differently, so all three spellings are accepted and `None` is honest about
/// a provider that reports no usage at all.
fn input_tokens_from_usage(usage: Option<&serde_json::Value>) -> Option<u64> {
    let usage = usage?;
    usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .or_else(|| usage.get("promptTokenCount"))
        .and_then(serde_json::Value::as_u64)
}

fn usage_has_input_tokens(usage: Option<&serde_json::Value>) -> bool {
    let Some(usage) = usage else {
        return false;
    };
    [
        "input_tokens",
        "prompt_tokens",
        "promptTokenCount",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
    ]
    .into_iter()
    .any(|key| {
        usage
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0
    })
}

/// Estimate a request history while counting system-role prompt blocks.
///
/// `compact::estimate_rich_messages_tokens` intentionally ignores system
/// messages because normal provider adapters move them to a separate system
/// field. The no-usage preflight needs a conservative estimate of the complete
/// request, including those blocks without changing the caller's history.
fn estimate_request_history_tokens(request_history: &[RichMessage]) -> i64 {
    compact::estimate_request_messages_tokens(request_history)
}

fn estimate_request_tool_tokens(tools: &[ToolDefinition]) -> i64 {
    if tools.is_empty() {
        return 0;
    }
    let serialized =
        serde_json::Value::Array(tools.iter().map(ToolDefinition::as_json).collect()).to_string();
    compact::pad_token_estimate(compact::rough_token_count(&serialized))
}

fn estimate_request_overhead_tokens(
    registry: &ToolRegistry,
    request_tools: &[ToolDefinition],
    request_additions: &[RichMessage],
    provider: api::ProviderKind,
) -> i64 {
    let mut request = registry.request_history_with_tools(&[], request_tools);
    request.extend_from_slice(request_additions);
    if registry.search_enabled {
        tool_discovery::insert_catalog(&mut request, &registry.search_pool, provider);
    }
    estimate_request_history_tokens(&request)
        .saturating_add(estimate_request_tool_tokens(request_tools))
}

fn request_plan_for_turn(
    definitions: &[ToolDefinition],
    deferred_tools: &HashSet<String>,
    conversation: &[RichMessage],
    carried: &HashSet<String>,
    search_enabled: bool,
    permissions: &Permissions,
    options: &api::RichOptions,
    final_answer: &query_helpers::FinalAnswerRecovery,
    continuation: &query_helpers::OutputContinuation,
    has_completed_tools: bool,
) -> (api::RichOptions, Vec<RichMessage>) {
    let mut options = options.clone();
    options.tools = tool_discovery::request_tools(
        definitions,
        deferred_tools,
        conversation,
        carried,
        search_enabled,
        permissions,
    );
    let mut request_additions = Vec::new();
    continuation.append_to_request(&mut request_additions);
    final_answer.prepare(&mut request_additions, &mut options, has_completed_tools);
    (options, request_additions)
}

/// Tokens the model is actually holding in context right now.
///
/// This is the figure the auto-compact threshold and the context panel must
/// compare against, and it is NOT the input half alone: Anthropic reports the
/// prompt as three separate fields (`input_tokens`, `cache_creation_input_tokens`,
/// `cache_read_input_tokens`) and on a long cached session the cache reads are
/// the overwhelming majority of the context. A threshold fed by `input_tokens`
/// therefore fires hundreds of thousands of tokens late — the turn is already
/// over the limit before compaction is considered. OpenAI-compatible wires fold
/// the cached part into `prompt_tokens` and report it again as
/// `cached_tokens`/`prompt_tokens_details.cached_tokens`, which
/// [`attachments::token_count_from_usage`] already knows how to read.
///
/// When the provider reported no usable usage (a fresh or resumed session before
/// its first turn, a zero-only usage object, or a wire that omits it), estimate
/// the complete request history, including request-only system/context prompt
/// blocks and the deferred-tool catalog, rather than suppressing compaction.
fn context_tokens_in_use(
    registry: &ToolRegistry,
    conversation: &[RichMessage],
    provider: api::ProviderKind,
    request_tools: &[ToolDefinition],
    request_additions: &[RichMessage],
) -> i64 {
    let Some(tokens) = registry
        .last_usage
        .as_ref()
        .map(crate::attachments::token_count_from_usage)
        .filter(|tokens| *tokens > 0)
        .map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX))
    else {
        // With no provider usage yet (fresh or resumed sessions), count the
        // request-only prompt and context that `request_history` adds after the
        // transcript estimate. The token estimator intentionally ignores
        // system-role messages, so treat those prompt blocks as ordinary text
        // for this conservative estimate only.
        let mut request = registry.request_history_with_tools(conversation, request_tools);
        request.extend_from_slice(request_additions);
        if registry.search_enabled {
            tool_discovery::insert_catalog(&mut request, &registry.search_pool, provider);
        }
        return estimate_request_history_tokens(&request)
            .saturating_add(estimate_request_tool_tokens(request_tools));
    };
    let request_overhead_tokens =
        estimate_request_overhead_tokens(registry, request_tools, request_additions, provider);
    // `tokenCountWithEstimation` (`tokens.ts:214-261`, the input
    // `autoCompact.ts:225` reads) is the newest response's full context PLUS a
    // rough estimate of every message appended after it. This port's usage is
    // not attached to a message, but every provider response is an assistant
    // turn, so the last assistant turn is that boundary: the prompt,
    // attachments and tool results that follow it have not been billed yet and
    // must be estimated on top of the reported usage. Returning the usage alone
    // (the previous shape) undercounted by exactly the new turn's bytes, so the
    // proactive check ran against the PREVIOUS request's context and could send
    // one over-threshold request before compacting.
    let tail_start = conversation
        .iter()
        .rposition(|message| message.role == "assistant")
        .map_or(0, |index| index.saturating_add(1));
    let tail = compact::estimate_rich_messages_tokens(&conversation[tail_start..]);
    let previous_overhead_tokens = registry.last_request_overhead_tokens.unwrap_or_default();
    let request_overhead_delta = request_overhead_tokens.saturating_sub(previous_overhead_tokens);
    tokens
        .saturating_add(tail)
        .saturating_add(request_overhead_delta)
}

/// Transcript path for a session, used for the `read the full transcript at:`
/// sentence in the compact continuation message.
fn session_transcript_path(state: &SessionState, session_id: &str) -> Option<String> {
    state
        .locator
        .as_ref()
        .and_then(|locator| locator.store().resolve_path(session_id).ok())
        .map(|path| path.to_string_lossy().into_owned())
}

/// Build the queue audit sink for the session that currently owns the queue.
///
/// The sink writes a sidecar JSONL beside the legacy transcript projection. It
/// is deliberately not the transcript itself: that file's append bookkeeping
/// assumes every line is a conversation turn or a synthetic queue pair, while
/// live audit events include cancellations and removes the mirror does not
/// model. The sidecar keeps those events durable without making the next
/// transcript save think its tail was edited.
fn queue_audit_sink_for(state: &SessionState) -> Option<Arc<dyn QueueAuditSink>> {
    let session = state.session.as_ref()?;
    let home = session::legacy_config_home().ok()?;
    let cwd = session
        .metadata
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    match session_jsonl::QueueAuditFileSink::start_for_session(&home, &cwd, &session.id) {
        Ok(sink) => Some(Arc::new(sink)),
        Err(error) => {
            eprintln!(
                "codeness: could not start the queue audit writer for {}: {error:#}",
                session.id
            );
            None
        }
    }
}

/// Point the shared queue at the active session's audit sink.
fn bind_queue_audit(queue: &TurnQueue, state: &SessionState) {
    queue.replace_audit_sink(queue_audit_sink_for(state));
}

/// Flush the old session's audit events, then clear both the commands and the
/// writer before the next session is bound. Callers that immediately resume or
/// branch call [`bind_queue_audit`] after installing the new session.
fn end_queue_audit_session(queue: &TurnQueue) {
    queue.flush_and_reset_for_session();
    let _ = queue.flush_audit_sink();
    queue.replace_audit_sink(None);
}

fn compact_transcript(session: &Session, prefix_count: usize) -> Result<String> {
    let system_count = session
        .messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    compact_transcript_range(session, system_count, prefix_count)
}

/// Serialize a message slice for a compaction prompt. `end` is clamped to
/// the message count; callers pass `index..len` for `/rewind`'s
/// "Summarize from here" arm.
///
/// The RICH track is preferred whenever it aligns with the text track. The text
/// track is one string per visible turn, so a summary built from it never sees
/// a single `tool_use` argument, `tool_result` body, read file, or applied edit —
/// the model is asked to "preserve file paths and decisions" about a
/// conversation in which every file path lived inside a tool result it was not
/// shown. Falling back to the text projection is still correct for a legacy
/// session that never had a rich track, and for a mid-turn interruption whose
/// two tracks disagree (the alignment check refuses those).
fn compact_transcript_range(session: &Session, start: usize, end: usize) -> Result<String> {
    let start = start.min(session.messages.len());
    let end = end.min(session.messages.len()).max(start);
    if let Some(rich) =
        session::rich_slice_for_messages(&session.messages, &session.rich_history, start, end)
    {
        return rich_conversation_transcript(rich);
    }
    let mut transcript = String::new();
    for message in &session.messages[start..end] {
        transcript.push_str(match message.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            other => other,
        });
        transcript.push_str(":\n");
        transcript.push_str(message.content.trim());
        transcript.push_str("\n\n");
    }
    Ok(cap_compact_transcript(transcript))
}

/// Plain legacy-history fallback: 240,000 final UTF-16 units, including the
/// middle omission marker. Rich histories use the shared record-aware cap.
fn cap_compact_transcript(transcript: String) -> String {
    debug_assert_eq!(
        compact::COMPACT_TRANSCRIPT_UTF16,
        MAX_COMPACT_TRANSCRIPT_TOKENS * 4
    );
    compact::cap_plain_compact_transcript(transcript)
}

fn request_compact_summary(
    client: &ApiClient,
    transcript: &str,
    instructions: &str,
    cancel: &api::CancellationToken,
) -> Result<String> {
    let instructions = instructions.trim();
    if instructions.chars().count() > MAX_COMPACT_INSTRUCTIONS {
        bail!("compact instructions cannot exceed {MAX_COMPACT_INSTRUCTIONS} characters");
    }
    // The ported legacy prompt (compact.rs, byte-pinned by
    // .tmp-vim-probe/compact/p22-verify.cjs against the real
    // src/services/compact/prompt.ts). The pre-existing invented ~450-char
    // instruction is retired; session.rs's <analysis>/<summary> formatter
    // parses the shape this prompt mandates. DELIBERATE residual divergence:
    // legacy's forked summarizer receives the real message history plus this
    // prompt as the last user message (compact.ts:440-441), while this
    // one-shot client flattens the transcript into the message because Rust
    // has no fork-with-prompt-cache path yet. The transcript suffix is our
    // wording, not legacy's.
    let prompt_head = compact::get_compact_prompt((!instructions.is_empty()).then_some(instructions));
    request_summary_text(client, &prompt_head, transcript, cancel)
}

/// `/rewind`'s "Summarize from here" request
/// (`partialCompactConversation(..., 'from')`,
/// `src/services/compact/compact.ts:772-1090`): the same provider call
/// as `/compact`, with `getPartialCompactPrompt(direction)` and the
/// custom instructions the caller merged from the `PreCompact` hook and
/// the user's optional inline context.
fn request_partial_compact_summary(
    client: &ApiClient,
    transcript: &str,
    instructions: Option<&str>,
    direction: compact::PartialCompactDirection,
    cancel: &api::CancellationToken,
) -> Result<String> {
    let instructions = instructions.map(str::trim).filter(|text| !text.is_empty());
    if instructions.is_some_and(|text| text.chars().count() > MAX_COMPACT_INSTRUCTIONS) {
        bail!("compact instructions cannot exceed {MAX_COMPACT_INSTRUCTIONS} characters");
    }
    let prompt_head = compact::get_partial_compact_prompt(instructions, direction);
    request_summary_text(client, &prompt_head, transcript, cancel)
}

/// Shared by parent and child summarizers; structured groups stay atomic.
fn drop_oldest_transcript(transcript: &str, token_gap: u64) -> Option<String> {
    compact::shrink_compact_transcript(transcript, token_gap)
}

/// Production [`extract_memories::MemorySelector`]: the ranking model call
/// behind relevant-memory recall, on the same aux transport the compact
/// summarizer uses (one system turn, one user turn, thinking disabled).
/// Legacy calls `sideQuery` with a JSON schema; this seam returns the raw
/// response text and the local selector logic validates it.
struct ClientMemorySelector<'a> {
    client: &'a ApiClient,
    cancel: api::CancellationToken,
}

impl extract_memories::MemorySelector for ClientMemorySelector<'_> {
    fn select_memories(&self, system: &str, user: &str) -> Result<String, String> {
        let messages = vec![
            Message::system(system.to_owned()),
            Message::user(user),
        ];
        self.client
            .send_complete_cancelable_aux(&messages, &self.cancel, api::AuxThinking::Disabled)
            .map_err(|error| error.to_string())
    }
}

/// The shared provider call both compact prompts use: one system turn,
/// one prompt turn, the token-limit retry, and the empty-response guard.
fn request_summary_text(
    client: &ApiClient,
    prompt_head: &str,
    transcript: &str,
    cancel: &api::CancellationToken,
) -> Result<String> {
    // A compaction request can itself exceed the provider limit when the
    // conversation is unusually dense. Legacy retries after dropping
    // whole API rounds from the head of the REAL history; this port sends
    // a flattened transcript inside one user message, where round-dropping
    // can only delete the whole request. So the retry operates on the
    // transcript itself: on prompt-too-long, drop the oldest records by
    // (at least) the provider-reported token gap and rebuild the prompt.
    // Manual and automatic compaction share this path.
    let mut transcript = transcript.to_owned();
    let mut ptl_attempts = 0i64;
    loop {
        let prompt = format!("{prompt_head}\n\nConversation to summarize:\n{transcript}");
        let request = vec![
            Message::system(
                "You produce loss-aware conversation handoff summaries for context compaction."
                    .to_owned(),
            ),
            Message::user(&prompt),
        ];
        // Legacy's summarizer forces thinking off
        // (`src/services/compact/compact.ts:1305` —
        // `thinkingConfig: { type: 'disabled' as const }`), and legacy derives
        // BOTH of its `hasThinking`-gated request fields from that: it sends
        // `temperature: 1` (`src/services/api/claude.ts:1699-1701`, spread at
        // `:1723`) and sends no `clear_thinking` context-management strategy
        // (`:1639-1643`). The plain `send_cancelable` has no way to say so — it
        // never sees a `RichOptions` — so the aux intent carries it. See
        // `AuxThinking`.
        match client.send_complete_cancelable_aux(&request, cancel, api::AuxThinking::Disabled) {
            Ok(summary) => {
                if summary.trim().is_empty() {
                    bail!("{}", compact::ERROR_MESSAGE_NO_SUMMARY);
                }
                if api::starts_with_api_error_prefix(&summary) {
                    bail!("{summary}");
                }
                return Ok(summary);
            }
            Err(error) => {
                let gap = error
                    .downcast_ref::<api::ProviderError>()
                    .and_then(api::ProviderError::prompt_too_long);
                ptl_attempts += 1;
                let Some(verdict) = gap else {
                    return Err(match compact::compact_summary_failure_text(&error) {
                        Some(text) => anyhow::anyhow!("{text}"),
                        None => error,
                    });
                };
                if ptl_attempts > compact::MAX_PTL_RETRIES {
                    return Err(error);
                }
                let token_gap = verdict.token_gap.unwrap_or(0);
                let Some(shorter) = drop_oldest_transcript(&transcript, token_gap) else {
                    return Err(error);
                };
                transcript = shorter;
            }
        }
    }
}

/// Apply one confirmed `/rewind` choice through the host's existing
/// session store and file-history seam.
///
/// `conversation` is `Session::rewind_to` alone (legacy's "Restore
/// conversation" leaves code untouched); `code` is `FileHistory::rewind`
/// alone; `both` runs the file restore first, exactly like the existing
/// `Action::Rewind` handler. "Summarize from here" reproduces
/// `partialCompactConversation(..., 'from')`: a provider summary of the
/// selected message onward replaces that tail, the earlier prefix and its
/// rich history stay, and the manual compact boundary is recorded.
fn apply_rewind_request(
    client: &ApiClient,
    registry: &mut ToolRegistry,
    state: &mut SessionState,
    messages: &mut Vec<Message>,
    permissions: &mut Permissions,
    request: tty::RewindRequest,
    shutdown: &lifecycle::ShutdownController,
) -> Result<String> {
    let locator = state
        .locator
        .as_ref()
        .context("session persistence is disabled")?;
    // The running session is the authoritative copy when the picker was
    // mounted over it; fall back to the store for any other id.
    let mut session = match state.session.as_ref() {
        Some(session) if session.id == request.session_id => session.clone(),
        _ => locator.load(&request.session_id)?,
    };
    let message_id = format!("message-count-{}", request.index);
    match request.action {
        // Code-only: restore the snapshot and leave the conversation
        // exactly as it is (`MessageSelector.tsx:216-223`).
        tty::RewindAction::Code => {
            let history = registry
                .file_history
                .as_mut()
                .context("file history is disabled")?;
            history.rewind(&message_id)?;
            return Ok("Restored code".to_owned());
        }
        tty::RewindAction::Nevermind => return Ok("Nothing restored".to_owned()),
        tty::RewindAction::Conversation | tty::RewindAction::Both => {
            if request.index > session.messages.len() {
                bail!(
                    "rewind checkpoint {} is beyond the session message count {}",
                    request.index,
                    session.messages.len()
                );
            }
            if request.action == tty::RewindAction::Both {
                if let Some(history) = registry.file_history.as_mut() {
                    history.rewind(&message_id)?;
                }
            }
            let original = session.clone();
            session.rewind_to(request.index)?;
            // Legacy `rewindConversationTo` restores the selected message's
            // `permissionMode` (`src/screens/REPL.tsx:3721-3728`); the session
            // method already chose it, so apply it to the live policy here.
            if let Some(mode) = session
                .metadata
                .permission_mode
                .as_deref()
                .and_then(permissions::PermissionMode::parse)
            {
                permissions.apply_mode(mode);
            }
            *messages = session.messages.clone();
            registry.history = session.replay_history_for_provider(client.api_format())?;
            // Rewinding truncates the newest turns; the batch recorded for each
            // removed turn would otherwise be zipped onto an older human turn.
            registry.turn_history.clear();
            registry.last_usage = None;
            registry.last_request_overhead_tokens = None;
            registry.last_input_tokens = None;
            session.metadata.last_usage = None;
            state.session = Some(session);
            if let Err(error) = state.save() {
                state.session = Some(original);
                return Err(error);
            }
            return Ok(if request.action == tty::RewindAction::Both {
                "Restored code and conversation".to_owned()
            } else {
                "Restored conversation".to_owned()
            });
        }
        tty::RewindAction::SummarizeFrom => {}
    }

    // "Summarize from here": the selected message starts the summarized
    // tail (`compact.ts:784-786`). The system prompt is never part of the
    // summarized slice; keeping it (or nothing) before the summary is
    // legacy's `messagesToKeep.length === 0` case.
    let system_count = session
        .messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    if request.index < system_count || request.index >= session.messages.len() {
        bail!("Nothing to summarize after the selected message.");
    }
    let messages_summarized = session.messages.len() - request.index;
    let cancel = api::CancellationToken::from_shutdown(&shutdown.cancellation_token());
    // Legacy runs `PreCompact` before the summarization request so a hook
    // can refuse it (`compact.ts:807-826`); `PostCompact` follows
    // (`:1044-1052`). The Rust hook payload has no custom-instruction
    // channel, so only block/diagnostic outcomes participate.
    match run_lifecycle_hook(
        registry,
        HookEvent::PreCompact,
        serde_json::json!({
            "event": "PreCompact",
            "trigger": "manual",
            "session_id": session.id,
            "messages_to_summarize": messages_summarized,
        }),
        &cancel,
    )? {
        HookOutcome::Block { reason } => bail!("pre-compact hook blocked: {reason}"),
        HookOutcome::Diagnostic { message } => {
            eprintln!("codeness: pre-compact hook: {message}");
        }
        HookOutcome::Allow | HookOutcome::Modified { .. } => {}
    }
    let transcript = compact_transcript_range(&session, request.index, session.messages.len())?;
    // `customInstructions = 'User context: ' + feedback` when no hook
    // supplied its own (`compact.ts:829-852`).
    let instructions = request
        .feedback
        .as_deref()
        .map(str::trim)
        .filter(|feedback| !feedback.is_empty())
        .map(|feedback| format!("User context: {feedback}"));
    let summary = request_partial_compact_summary(
        client,
        &transcript,
        instructions.as_deref(),
        compact::PartialCompactDirection::From,
        &cancel,
    )?;
    let transcript_path = session_transcript_path(state, &session.id);
    let discovered = tool_discovery::session_discovered(&session)
        .into_iter()
        .collect();
    let original = session.clone();
    session.compact_from_with_boundary(
        request.index,
        &summary,
        session::CompactTrigger::Manual,
        registry.last_input_tokens.unwrap_or(0),
        false,
        transcript_path.as_deref(),
        false,
        request.feedback.clone(),
        discovered,
    )?;
    match run_lifecycle_hook(
        registry,
        HookEvent::PostCompact,
        serde_json::json!({
            "event": "PostCompact",
            "trigger": "manual",
            "session_id": session.id,
            "messages_summarized": messages_summarized,
        }),
        &cancel,
    )? {
        HookOutcome::Block { reason } => bail!("post-compact hook blocked: {reason}"),
        HookOutcome::Diagnostic { message } => {
            eprintln!("codeness: post-compact hook: {message}");
        }
        HookOutcome::Allow | HookOutcome::Modified { .. } => {}
    }
    *messages = session.messages.clone();
    registry.history = session.replay_history_for_provider(client.api_format())?;
    // Suffix compaction replaced the newest (non-meta) turns with a summary:
    // the tag log and the usage snapshot both described the removed tail.
    registry.turn_history.clear();
    registry.last_usage = None;
    registry.last_request_overhead_tokens = None;
    registry.last_input_tokens = None;
    session.metadata.last_usage = None;
    state.session = Some(session);
    if let Err(error) = state.save() {
        state.session = Some(original);
        return Err(error);
    }
    Ok("Conversation summarized".to_owned())
}

fn compact_command(
    options: &Options,
    args: &cli_args::GenericArgs,
    shutdown: &lifecycle::ShutdownController,
) -> Result<()> {
    let instructions = args.args.join(" ");
    let settings = Settings::load(options)?;
    let client = match settings.provider {
        Some(kind) => ApiClient::new_for_provider(settings.clone(), kind)?,
        None => ApiClient::new(settings.clone())?,
    };
    let locator = SessionLocator::new(&settings.data_dir)?;
    let mut session = locator
        .latest_for_cwd(&std::env::current_dir()?)?
        .context("no Rust-native session found in this working directory")?;
    let prefix_count = session.compact_prefix_count()?;
    let system_count = session
        .messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    let transcript = compact_transcript(&session, prefix_count)?;
    let cancel = api::CancellationToken::from_shutdown(&shutdown.cancellation_token());
    let summary = request_compact_summary(&client, &transcript, &instructions, &cancel)?;
    let transcript_path = locator
        .store()
        .resolve_path(&session.id)
        .ok()
        .map(|path| path.to_string_lossy().into_owned());
    let discovered_tools = tool_discovery::session_discovered(&session)
        .into_iter()
        .collect();
    session.compact_with_boundary(
        prefix_count,
        &summary,
        session::CompactTrigger::Manual,
        // No provider turn has run in this process, so no real input-token count
        // exists; 0 is the honest value rather than a fabricated estimate.
        0,
        false,
        transcript_path.as_deref(),
        false,
        None,
        discovered_tools,
    )?;
    locator.save(&session)?;
    println!(
        "Compacted conversation: summarized {} messages; retained {}.",
        prefix_count - system_count,
        session.messages.len()
    );
    Ok(())
}

/// `--dump-system-prompt`: render the system prompt this build would send and
/// exit without contacting a provider.
///
fn dump_system_prompt(argv: &[String]) -> Result<()> {
    // `parse_with_explicit`, not the derive's `try_parse_from`: the diagnostics
    // must go through the commander mapping like every other argv shape. A
    // `--dump-system-prompt --input-format bogus` run reaches this path, so the
    // raw clap text would leak here even though the main parser is mapped.
    let (options, _explicit) = cli_args::parse_with_explicit(argv)?;
    skills::set_skills_disabled(options.disable_slash_commands);
    skills::install_bundled_skill_catalog(options.bundled_skill_catalog.as_deref())?;
    validation::validate(&options)?;
    if let Some(sources) = options.setting_sources.as_deref() {
        let sources = config::parse_setting_sources_flag(sources).map_err(anyhow::Error::msg)?;
        config::set_allowed_setting_sources(&sources);
    }
    if let Some(text) = system_prompt(&options, None)? {
        println!("{text}");
        return Ok(());
    }
    // No provider construction, keychain reads, MCP connections or hooks.
    let model = options
        .model
        .clone()
        .or_else(|| std::env::var("ANTHROPIC_MODEL").ok())
        .unwrap_or_else(|| "claude-sonnet-4-6".into());
    let provider = options
        .provider
        .as_deref()
        .and_then(api::ProviderKind::from_name)
        .or_else(|| options.api_format.map(api::ProviderKind::from_format))
        .unwrap_or(api::ProviderKind::Anthropic);
    let prompt = capture_default_prompt(
        &options,
        &model,
        provider,
        HashSet::new(),
        crate::tools::tool_search_enabled_for_session(),
        false,
        &options.plugin_dir,
        false,
    )?;
    let mut sections = system_prompt::sections(&prompt.input, &[]);
    if let Some(append) = prompt_append(&options)?.filter(|value| !value.is_empty()) {
        sections.push(append);
    }
    // The dynamic boundary is cache metadata (`prompts.ts:114-115`), never
    // model-facing text; the dump must not print it.
    let sections: Vec<&str> = sections
        .iter()
        .map(String::as_str)
        .filter(|section| *section != system_prompt::SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
        .collect();
    println!("{}", sections.join("\n"));
    Ok(())
}

/// `codeness daemon [start|status|stop]`.
///
/// `status`/`stop` are real lease operations. `start` runs the foreground
/// supervisor over the registered probe worker
/// ([`lifecycle::registered_daemon_workers`]), mirroring the legacy
/// `daemonMain` fast path (`src/entrypoints/cli.tsx:164-180`).
fn dispatch_daemon(argv: &[String], shutdown: &lifecycle::ShutdownController) -> Result<()> {
    let paths = bootstrap::LifecyclePaths::resolve()?;
    paths.ensure()?;
    let sub = &argv[2..];
    if lifecycle::DaemonCommand::parse(sub) == lifecycle::DaemonCommand::Start {
        let workers = lifecycle::registered_daemon_workers();
        match lifecycle::run_daemon(
            &paths.daemon_lease,
            "codeness",
            &workers,
            shutdown,
            Duration::from_millis(100),
        )? {
            lifecycle::DaemonStartOutcome::Ran(run) => {
                println!(
                    "daemon stopped: pid {} exit {} workers {}",
                    run.pid,
                    run.exit_code,
                    run.workers.len()
                );
                std::process::exit(run.exit_code);
            }
            lifecycle::DaemonStartOutcome::AlreadyRunning(info) => {
                eprintln!(
                    "daemon already running: pid {} (kind {})",
                    info.pid, info.kind
                );
                std::process::exit(lifecycle::LifecycleExitCode::AlreadyRunning.code());
            }
        }
    }
    let outcome = lifecycle::daemon_command(&paths.daemon_lease, sub, Duration::from_secs(5))?;
    lifecycle::emit_outcome(&outcome, &mut io::stdout(), &mut io::stderr())?;
    std::process::exit(outcome.exit_code.code());
}

/// `codeness remote-control [options]` — the bridge host entry point.
///
/// This round wires the first production slice: argument parsing (help and
/// parse errors, both testable without a server), host configuration, and
/// environment registration through [`bridge_main::HttpBridgeApiClient`].
/// The poll loop and session spawning remain unported seams (documented in
/// `docs/rust-rewrite/PROGRESS.md`), so a successful registration reports
/// the environment and exits rather than claiming a running host.
fn dispatch_remote_control(argv: &[String]) -> Result<()> {
    let args: Vec<String> = argv
        .iter()
        .skip(1)
        .filter(|arg| {
            !matches!(
                arg.as_str(),
                "remote-control"
                    | "rc"
                    | "remote"
                    | "sync"
                    | "bridge"
                    | "--remote-control"
                    | "--remote"
                    | "--rc"
            )
        })
        .cloned()
        .collect();
    let parsed = bridge_main::parse_args(&args);
    if parsed.help {
        print!(
            "{}",
            bridge_main::help_text(
                bridge_main::KAIROS_FEATURE_ON,
                false,
                &bridge_main::EXTERNAL_PERMISSION_MODES
            )
        );
        return Ok(());
    }
    if let Some(error) = parsed.error {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    // `getBridgeAccessToken` (`bridgeConfig.ts:38-40`): override, then the
    // stored OAuth token. No token means not logged in — fail loudly.
    let config_dir = auth::config_dir()?;
    let Some(token) = auth::stored_access_token(&config_dir) else {
        bail!("Not logged in. Run `codeness auth login` first.");
    };
    // `getBridgeBaseUrl` (`bridgeConfig.ts:46-48`): ant override, then the
    // OAuth config's production base URL.
    let base_url = if std::env::var("USER_TYPE").ok().as_deref() == Some("ant")
        && let Ok(override_url) = std::env::var("CLAUDE_BRIDGE_BASE_URL")
        && !override_url.trim().is_empty()
    {
        override_url
    } else {
        files_api::DEFAULT_API_BASE_URL.to_owned()
    };
    // Legacy refuses plain-HTTP base URLs except for localhost
    // (`bridgeMain.ts:2185-2193`).
    if base_url.starts_with("http://")
        && !base_url.contains("localhost")
        && !base_url.contains("127.0.0.1")
    {
        eprintln!(
            "Error: Remote Control base URL uses HTTP. Only HTTPS or localhost HTTP is allowed."
        );
        std::process::exit(1);
    }
    let session_ingress_url = if std::env::var("USER_TYPE").ok().as_deref() == Some("ant")
        && let Ok(override_url) = std::env::var("CLAUDE_BRIDGE_SESSION_INGRESS_URL")
        && !override_url.trim().is_empty()
    {
        override_url
    } else {
        base_url.clone()
    };
    let dir = std::env::current_dir()?.to_string_lossy().into_owned();
    // Effective spawn mode (`bridgeMain.ts:2278-2302`): resume > flag >
    // saved project pref > default. The saved pref is read here (its writer
    // is the interactive first-run prompt, which needs a TTY dialog and is
    // not ported). Worktree is only available inside a git repository.
    let resuming = parsed.session_id.is_some() || parsed.continue_session;
    let saved_spawn_mode = {
        let cwd = std::env::current_dir()?;
        let project_key =
            config::project_path_for_config(&cwd, Some(&prompt_memory::canonical_git_root(&cwd)));
        let raw = std::fs::read_to_string(
            config::SettingsPaths::resolve_with_settings(None)?.legacy_global_config_file(),
        )
        .ok()
        .and_then(|contents| {
            serde_json::from_str::<serde_json::Value>(contents.trim_start_matches('\u{feff}')).ok()
        });
        let raw_pref = raw
            .as_ref()
            .map(|value| {
                config::current_project_config(value, &project_key)["remoteControlSpawnMode"]
                    .as_str()
                    .map(str::to_owned)
            })
            .flatten();
        let worktree_available = prompt_memory::canonical_git_root(&cwd)
            .join(".git")
            .exists();
        if raw_pref.as_deref() == Some("worktree") && !worktree_available {
            eprintln!(
                "Warning: Saved spawn mode is worktree but this directory is not a git repository. Falling back to same-dir."
            );
        }
        bridge_main::saved_spawn_mode(raw_pref.as_deref(), worktree_available)
    };
    let spawn_mode =
        bridge_main::effective_spawn_mode(resuming, parsed.spawn_mode, saved_spawn_mode);
    let config = bridge_main::BridgeConfig {
        dir,
        machine_name: std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_owned()),
        branch: String::new(),
        git_repo_url: None,
        max_sessions: match spawn_mode {
            bridge_main::SpawnMode::SingleSession => 1.0,
            _ => parsed.capacity.unwrap_or(32.0),
        },
        spawn_mode,
        verbose: parsed.verbose,
        sandbox: parsed.sandbox,
        bridge_id: attachments::new_uuid(),
        worker_type: "claude_code".to_owned(),
        environment_id: attachments::new_uuid(),
        reuse_environment_id: parsed.session_id.clone(),
        api_base_url: base_url.clone(),
        session_ingress_url,
        debug_file: parsed.debug_file.clone(),
        session_timeout_ms: parsed.session_timeout_ms,
    };
    use bridge_main::{BridgeApiClient as _, BridgeLogger as _};
    let mut api_deps = bridge_api::BridgeApiDeps::new(
        base_url,
        env!("CARGO_PKG_VERSION"),
        Box::new(move || Some(token.clone())),
    );
    // `getTrustedDeviceToken()` (`bridgeApi.ts:84-87`): sends
    // `X-Trusted-Device-Token` when the live gate is on and a token exists.
    api_deps.get_trusted_device_token = Some(bridge_init::trusted_device_token_provider());
    let client = bridge_main::HttpBridgeApiClient::new(api_deps);
    let logger = bridge_main::StderrBridgeLogger;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let registered = runtime
        .block_on(client.register_bridge_environment(&config))
        .map_err(|error| anyhow::anyhow!("registration failed: {error}"))?;
    logger.print_banner(&config, &registered.environment_id);
    println!("{}", registered.environment_id);

    // The host loop runs until Ctrl-C; everything past this point needs the
    // session spawner, whose deps carry the child CLI path and environment.
    use std::collections::BTreeMap;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let stop = std::sync::Arc::clone(&stop);
        let _ = ctrlc::set_handler(move || {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    }
    let spawner_deps = std::sync::Arc::new(session_runner::SessionSpawnerDeps {
        exec_path: std::env::current_exe()?.to_string_lossy().into_owned(),
        script_args: Vec::new(),
        env: std::env::vars().collect::<BTreeMap<_, _>>(),
        verbose: config.verbose,
        sandbox: config.sandbox,
        debug_file: config.debug_file.clone(),
        permission_mode: parsed.permission_mode.clone(),
        user_type: std::env::var("USER_TYPE").ok(),
        tmp_dir: None,
        on_debug: std::sync::Arc::new(|message| eprintln!("{message}")),
        on_activity: None,
        on_permission_request: None,
        stderr_forward: None,
        transcript_factory: None,
        clock: std::sync::Arc::new(session_runner::SystemClock),
    });
    let spawner = bridge_main::RunnerSessionSpawner::new(spawner_deps);
    runtime.block_on(bridge_main::run_bridge_host(
        &config,
        &registered,
        &client,
        &spawner,
        &logger,
        &bridge_main::TokioSleeper,
        &bridge_main::default_poll_interval_config(),
        move || stop.load(std::sync::atomic::Ordering::SeqCst),
    ))?;
    Ok(())
}

/// Legacy's worktree-flag predicate for the tmux fast path
/// (`src/entrypoints/cli.tsx:249`): the short flag, the long flag, or
/// `--worktree=<name>`. clap also reads `-w<name>` as the same option, and
/// legacy's commander parses it as `worktree=<name>`, so it must count here
/// too: otherwise `-wtopic --tmux` would answer the missing-worktree text
/// that legacy never prints for it.
fn has_worktree_flag(argv: &[String]) -> bool {
    // Two predicates, because legacy answers from two places:
    // - the parser's worktree option (before `--`), where every `-w` spelling
    //   counts, and the action body refuses Windows for all of them;
    // - the entrypoint's position-blind raw scan (`cli.tsx:249-250`), which
    //   still opens the fast path for a literal `--worktree`/`--worktree=`
    //   behind `--`, but not for a `-w<name>` operand there.
    let mut seen_separator = false;
    for argument in argv.iter().skip(1) {
        if argument == "--" {
            seen_separator = true;
            continue;
        }
        if argument == "--worktree" || argument.starts_with("--worktree=") {
            return true;
        }
        if !seen_separator
            && (argument == "-w" || (argument.starts_with("-w") && argument.len() > 2))
        {
            return true;
        }
    }
    false
}

fn dispatch_fast_path(target: DispatchTarget, argv: &[String]) -> Result<()> {
    if target == DispatchTarget::RemoteControl
        && argv.get(1).map(String::as_str) == Some("remote")
        && argv.get(2).map(String::as_str) == Some("endpoint")
        && argv.len() == 4
    {
        let endpoint = lifecycle::RemoteEndpoint::parse(&argv[3])?;
        println!("{}", endpoint.as_url());
        return Ok(());
    }
    if target == DispatchTarget::RemoteControl
        && !matches!(
            argv.get(1).map(String::as_str),
            Some("remote") if argv.get(2).map(String::as_str) == Some("endpoint")
        )
    {
        return dispatch_remote_control(argv);
    }
    if target == DispatchTarget::Background || target == DispatchTarget::SessionUtility {
        if target == DispatchTarget::SessionUtility
            && !matches!(
                argv.get(1).map(String::as_str),
                Some("ps" | "logs" | "attach" | "kill")
            )
        {
            bail!("usage: codeness ps | logs <id> [--follow] | attach <id> | kill <id>");
        }
        let paths = bootstrap::LifecyclePaths::resolve()?;
        if target == DispatchTarget::Background {
            let request: Vec<String> = argv
                .iter()
                .skip(1)
                .filter(|arg| !matches!(arg.as_str(), "--bg" | "--background"))
                .cloned()
                .collect();
            if request
                .iter()
                .any(|arg| arg.starts_with("--bg=") || arg.starts_with("--background="))
            {
                bail!("background flag does not accept a value");
            }
            let mut parsed = vec![argv[0].clone()];
            parsed.extend(request.iter().cloned());
            let options = Options::try_parse_from(parsed)?;
            validation::validate(&options)?;
            if options.prompt_text().trim().is_empty()
                || options.input_format == InputFormat::StreamJson
                || options.command.is_some()
            {
                bail!("--background requires a print-mode text prompt");
            }
            if request.is_empty() || !options.print {
                bail!("--background requires -p and a prompt; interactive attach is unavailable");
            }
            let id = format!(
                "bg-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis()
            );
            paths.ensure()?;
            let registry = lifecycle::BackgroundSessionRegistry::new(&paths.background_dir)?;
            let record = lifecycle::start_background(
                &registry,
                &std::env::current_exe()?,
                &id,
                &request,
                &std::env::current_dir()?,
            )?;
            println!("{}", serde_json::to_string(&record)?);
            return Ok(());
        }
        paths.ensure()?;
        let registry = lifecycle::BackgroundSessionRegistry::new(paths.background_dir)?;
        let id = argv.get(2).map(String::as_str);
        match argv.get(1).map(String::as_str) {
            Some("ps") if id.is_none() => {
                for record in registry.list()? {
                    println!("{}", serde_json::to_string(&registry.refresh(&record.id)?)?);
                }
                return Ok(());
            }
            Some("logs") => {
                let (id, follow) = parse_session_utility_args(&argv[2..], "logs")?;
                let mut stdout = std::io::stdout().lock();
                if follow {
                    registry.follow_log(&id, &mut stdout, Duration::from_millis(100))?;
                } else {
                    let bytes = registry.read_log(&id, 1024 * 1024)?;
                    std::io::Write::write_all(&mut stdout, &bytes)?;
                }
                return Ok(());
            }
            Some("attach") => {
                let (id, _) = parse_session_utility_args(&argv[2..], "attach")?;
                let mut stdout = std::io::stdout().lock();
                registry.follow_log(&id, &mut stdout, Duration::from_millis(100))?;
                return Ok(());
            }
            Some("kill") if argv.len() == 3 => {
                let id = id.context("daemon kill requires a task ID")?;
                println!(
                    "{}",
                    serde_json::to_string(&registry.stop(id, Duration::from_secs(2))?)?
                );
                return Ok(());
            }
            _ => bail!("usage: codeness ps | logs <id> [--follow] | attach <id> | kill <id>"),
        }
    }
    // `--tmux` (`src/main.tsx:1173-1186`). Legacy's entrypoint takes the
    // `--worktree --tmux` fast path only when both flags are present
    // (`src/entrypoints/cli.tsx:248-274`); on Windows that path exits with
    // `--tmux is not supported on Windows` (`src/utils/worktree.ts:1184-1189`).
    // A bare `--tmux` never enters it and stays on commander's action, which
    // refuses the pair first (`src/main.tsx:1176-1178`). Both are `Error: …`
    // on stderr plus rc 1, so they are `ValidationError`s: `bail!` here would
    // take the run-error arm and prepend `codeness:`, which neither site prints.
    if target == DispatchTarget::Worktree {
        let message = if has_worktree_flag(argv) {
            "--tmux is not supported on Windows"
        } else {
            "--tmux requires --worktree"
        };
        return Err(validation::TmuxRefusal(message.to_owned()).into());
    }
    let service = match target {
        DispatchTarget::Update => "update",
        DispatchTarget::ChromeMcp => "Chrome MCP server",
        // Unreachable: handled above, before any stub. Kept only so the match
        // stays exhaustive; if it ever prints, the early return broke.
        DispatchTarget::ChromeNativeHost => "Chrome native host",
        DispatchTarget::ComputerUse => "computer-use integration",
        DispatchTarget::DaemonWorker => "daemon worker",
        DispatchTarget::RemoteControl => "remote-control transport",
        DispatchTarget::Daemon => "daemon service",
        DispatchTarget::SessionUtility | DispatchTarget::Background => unreachable!(),
        DispatchTarget::Template => "templates",
        DispatchTarget::EnvironmentRunner => "environment runner",
        DispatchTarget::SelfHostedRunner => "self-hosted runner",
        DispatchTarget::Worktree => "worktree/tmux integration",
        DispatchTarget::DumpSystemPrompt => "system prompt dump",
        DispatchTarget::Version | DispatchTarget::Main => unreachable!(),
    };
    bail!("CodeNess {service} is unavailable in this build")
}

fn parse_session_utility_args(args: &[String], command: &str) -> Result<(String, bool)> {
    let mut id = None;
    let mut follow = false;
    for argument in args {
        match argument.as_str() {
            "--follow" | "-f" if command == "logs" => follow = true,
            value if value.starts_with('-') => {
                bail!("unknown {command} option: {value}");
            }
            value if id.is_none() => id = Some(value.to_owned()),
            _ => bail!(
                "usage: codeness {command} <id>{}",
                if command == "logs" { " [--follow]" } else { "" }
            ),
        }
    }
    id.context(format!(
        "usage: codeness {command} <id>{}",
        if command == "logs" { " [--follow]" } else { "" }
    ))
    .map(|id| (id, follow))
}






















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































fn stdin_lines() -> mpsc::Receiver<io::Result<String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        loop {
            let mut line = String::new();
            let result = std::io::BufRead::read_line(&mut lock, &mut line).map(|_| line);
            let done = result.as_ref().map_or(true, String::is_empty);
            if tx.send(result).is_err() || done {
                break;
            }
        }
    });
    rx
}

fn next_stdin_line(
    rx: &mpsc::Receiver<io::Result<String>>,
    shutdown: &lifecycle::ShutdownController,
) -> Result<Option<String>> {
    loop {
        if shutdown.requested() {
            bail!("stdin read cancelled");
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(line)) if line.is_empty() => return Ok(None),
            Ok(Ok(line)) => return Ok(Some(line)),
            Ok(Err(error)) => return Err(error).context("could not read stdin"),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("stdin reader stopped unexpectedly"),
        }
    }
}

fn stream_prompt(value: &serde_json::Value) -> Result<String> {
    match crate::output::stream_input(value)? {
        crate::output::StreamInput::Prompt(prompt) => Ok(prompt),
        _ => bail!("stream-json input requires a user prompt"),
    }
}

fn replay_assistant_frame(
    value: &serde_json::Value,
    messages: &mut Vec<Message>,
    registry: &mut ToolRegistry,
) {
    if let Some((message, rich)) = crate::output::replay_assistant_message(value) {
        messages.push(message);
        registry.history.push(rich);
    }
}

/// Handle one stream-json frame. `Some(prompt)` is a user turn; `None` means the
/// frame was history or transport bookkeeping and the loop continues
/// (`src/cli/print.ts:4019-4052`).
fn stream_frame_prompt(
    value: &serde_json::Value,
    messages: &mut Vec<Message>,
    registry: &mut ToolRegistry,
    writer: &OutputWriter,
    replay_user_messages: bool,
) -> Result<Option<String>> {
    match crate::output::stream_input(value)? {
        crate::output::StreamInput::Prompt(prompt) => Ok(Some(prompt)),
        crate::output::StreamInput::Assistant(frame) => {
            replay_assistant_frame(&frame, messages, registry);
            if replay_user_messages {
                writer.write_message_stdout(&StructuredMessage::Replay { value: frame })?;
            }
            Ok(None)
        }
        crate::output::StreamInput::System => Ok(None),
        crate::output::StreamInput::ControlResponse(frame) => {
            if replay_user_messages {
                writer.write_message_stdout(&StructuredMessage::Replay { value: frame })?;
            }
            Ok(None)
        }
        crate::output::StreamInput::Ignore => Ok(None),
    }
}

fn read_prompt(
    options: &Options,
    prompt: String,
    shutdown: &lifecycle::ShutdownController,
) -> Result<String> {
    if !prompt.is_empty() {
        return Ok(prompt);
    }
    let rx = stdin_lines();
    let mut input = String::new();
    while let Some(line) = next_stdin_line(&rx, shutdown)? {
        input.push_str(&line);
    }
    if options.input_format == InputFormat::StreamJson {
        let value: serde_json::Value = serde_json::from_str(input.trim())
            .context("stream-json input must contain a JSON object")?;
        return stream_prompt(&value);
    }
    Ok(input)
}

fn system_prompt(options: &Options, existing: Option<&str>) -> Result<Option<String>> {
    let replacement = if let Some(value) = &options.system_prompt {
        Some(value.clone())
    } else if let Some(path) = &options.system_prompt_file {
        Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("could not read {}", path.display()))?,
        )
    } else {
        None
    };
    let append = prompt_append(options)?;
    // When resuming, a different append cannot be safely separated from the
    // persisted prompt. Keep the saved value only when the suffix is identical.
    if let (Some(saved), None, Some(append)) = (existing, replacement.as_ref(), append.as_ref()) {
        if saved == append || saved.ends_with(&format!("\n{append}")) {
            return Ok(Some(saved.to_owned()));
        }
        bail!(
            "cannot apply a new --append-system-prompt to a resumed session; supply --system-prompt to replace its saved base explicitly"
        );
    }
    Ok(
        match (replacement.or_else(|| existing.map(str::to_owned)), append) {
            (Some(base), Some(append)) => Some(system_prompt::wire_text(&[base], Some(&append))),
            (Some(base), None) => Some(base),
            (None, _) => None,
        },
    )
}

fn prompt_append(options: &Options) -> Result<Option<String>> {
    if let Some(value) = &options.append_system_prompt {
        Ok(Some(value.clone()))
    } else if let Some(path) = &options.append_system_prompt_file {
        Ok(Some(std::fs::read_to_string(path).with_context(|| {
            format!("could not read {}", path.display())
        })?))
    } else {
        Ok(None)
    }
}

struct DefaultPrompt {
    input: system_prompt::PromptInput,
    index: Option<prompt_memory::MemoryIndex>,
    /// The environment `input.environment` was rendered from.
    ///
    /// Legacy caches the section itself (`systemPromptSection('env_info_simple',
    /// …)`, `src/constants/prompts.ts:499`) and clears that cache where the
    /// worktree can change mid-session (`EnterWorktreeTool.ts:99`,
    /// `ExitWorktreeTool.ts:143` — "so env_info_simple recomputes with worktree
    /// context"), while `getSystemPrompt` is rebuilt for every user turn
    /// (`src/screens/REPL.tsx:2804`). Keeping the capture is what lets
    /// [`DefaultPrompt::refresh_live_environment`] re-render the same section
    /// the same way without repeating the settings, memory or skill discovery
    /// that produced the rest of the prompt. `None` in `--bare` mode, whose
    /// prompt carries no environment section at all.
    environment: Option<prompt_environment::PromptEnvironmentInput>,
}

impl DefaultPrompt {
    /// Re-render the cwd/worktree half of the environment section.
    ///
    /// The section is a snapshot except for the two lines legacy lets move: the
    /// primary working directory (`getCwd()` in `computeSimpleEnvInfo`) and the
    /// worktree note, which `getCurrentWorktreeSession()` gates
    /// (`src/constants/prompts.ts:674-681`). Both are process state a mid-session
    /// `EnterWorktree`/`ExitWorktree` changes without restarting the prompt
    /// capture, which is why legacy clears the section cache at those two call
    /// sites. Everything else stays the startup value on purpose: `is_git`
    /// mirrors legacy's memoized `getIsGit` (`src/utils/git.ts:218`), and the
    /// OS and shell lines stay fixed. Model changes refresh independently.
    ///
    /// A no-op when neither value moved, so an unchanged turn re-sends the exact
    /// bytes the previous request cached rather than a re-rendered copy.
    fn refresh_live_environment(&mut self, cwd: &std::path::Path, is_worktree: bool) {
        let cwd = prompt_environment::display_path(cwd);
        // `--bare` renders `CWD: {cwd}` on every request
        // (`src/constants/prompts.ts:452`), so its prompt reads the live value
        // even though it has no environment section to re-render.
        self.input.cwd = cwd.clone();
        let Some(environment) = self.environment.as_mut() else {
            return;
        };
        if environment.cwd == cwd && environment.is_worktree == is_worktree {
            return;
        }
        environment.cwd = cwd;
        environment.is_worktree = is_worktree;
        self.input.environment = prompt_environment::compute_simple_env_info(environment);
    }
}

fn load_default_prompt(
    options: &Options,
    client: &ApiClient,
    registry: &mut ToolRegistry,
    plugin_dirs: &[std::path::PathBuf],
    is_worktree: bool,
) -> Result<DefaultPrompt> {
    let has_skills = if options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE") {
        false
    } else {
        registry
            .local
            .skill_sources_mut()
            .discover()?
            .iter()
            .any(|skill| !skill.disable_model_invocation)
            || skills::bundled_skills()
                .iter()
                .any(|skill| !skill.disable_model_invocation)
    };
    capture_default_prompt(
        options,
        &client.model(),
        client.provider(),
        registry
            .definitions
            .iter()
            .map(|tool| tool.name.clone())
            .collect(),
        // `isToolSearchEnabledOptimistic()` for the request this session will
        // send, not merely "the table contains ToolSearch". The table keeps the
        // tool even when the request filter removes it (a third-party base URL
        // without `ENABLE_TOOL_SEARCH`, a model without tool-search support), so
        // deriving the prompt from the raw table emitted "load it with
        // ToolSearch" beside no ToolSearch tool and suppressed the directly-sent
        // task-tool guidance. `capture_default_prompt` passes this straight to
        // `PromptInput::tool_search_enabled`.
        crate::tools::tool_search_enabled_for_session(),
        has_skills,
        plugin_dirs,
        is_worktree,
    )
}

fn prompt_uses_global_cache(provider: api::ProviderKind) -> bool {
    provider == api::ProviderKind::Anthropic
        && !config::env_truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS")
        && !config::env_truthy("CLAUDE_CODE_USE_BEDROCK")
        && !config::env_truthy("CLAUDE_CODE_USE_VERTEX")
        && !config::env_truthy("CLAUDE_CODE_USE_FOUNDRY")
}

fn capture_default_prompt(
    options: &Options,
    model: &str,
    provider: api::ProviderKind,
    tools: HashSet<String>,
    tool_search_enabled: bool,
    has_skills: bool,
    plugin_dirs: &[std::path::PathBuf],
    is_worktree: bool,
) -> Result<DefaultPrompt> {
    let cwd = std::env::current_dir()?;
    let deferred_tools = tools
        .iter()
        .filter(|name| crate::tools::is_deferred_tool_name(name))
        .cloned()
        .collect();
    let mut input = system_prompt::PromptInput {
        bare: options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE"),
        compatible_provider: !provider.is_anthropic_messages(),
        cwd: cwd.to_string_lossy().into_owned(),
        date: prompt_environment::get_session_start_date().into(),
        internal_user: std::env::var("USER_TYPE").as_deref() == Ok("ant"),
        interactive: !options.print,
        // `shouldUseGlobalCacheScope()` (`src/utils/betas.ts:227-232`) is the
        // same gate the adapter uses (`api::PromptCacheGates::global_scope_enabled`):
        // first-party Anthropic only, killed by
        // `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS`. `getSystemPrompt` inserts
        // `SYSTEM_PROMPT_DYNAMIC_BOUNDARY` under this gate
        // (`src/constants/prompts.ts:573`); without it the static section and
        // the dynamic tail merge into one element and
        // `splitSysPromptPrefix` can never produce the `scope:'global'` block.
        global_cache: prompt_uses_global_cache(provider),
        tools,
        deferred_tools,
        has_skills,
        // The production prompt must describe the request that will be sent.
        // `None` is the hand-built/source-oracle inference from the raw tool
        // set, which is wrong exactly when the request filter strips the tool.
        tool_search_enabled: Some(tool_search_enabled),
        ..system_prompt::PromptInput::default()
    };
    if input.bare {
        return Ok(DefaultPrompt {
            input,
            index: None,
            environment: None,
        });
    }
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let enabled = config::enabled_setting_sources();
    let policy = config::local_policy_sources(&paths);
    let merged = config::load_settings_with_errors(&paths, &enabled, &policy, None).settings;
    let mut additional = options.add_dir.clone();
    for value in merged["permissions"]["additionalDirectories"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(path) = value.as_str() {
            let path = std::path::PathBuf::from(path);
            let path = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            if !additional.contains(&path) {
                additional.push(path);
            }
        }
    }
    // `permissionSetup.ts:912-928`: when `process.env.PWD` is a DIFFERENT
    // SPELLING of the original cwd (a symlink / alias, e.g. `E:/repo` against
    // `E:\\repo`), the permission context seeds it into
    // `additionalWorkingDirectories`, and `computeSimpleEnvInfo` lists it under
    // "Additional working directories" (`prompts.ts:684-687`). The comparison
    // is textual, exactly as legacy's `processPwd !== getOriginalCwd()`, so the
    // alias is kept even though it resolves to the same directory.
    if let Some(pwd) = std::env::var_os("PWD").map(std::path::PathBuf::from) {
        let pwd_text = pwd.to_string_lossy().into_owned();
        let cwd_text = cwd.to_string_lossy().into_owned();
        if !pwd_text.is_empty()
            && pwd_text != cwd_text
            && std::fs::canonicalize(&pwd).ok() == std::fs::canonicalize(&cwd).ok()
            && !additional.contains(&pwd)
        {
            additional.push(pwd);
        }
    }
    let mut environment =
        prompt_environment::PromptEnvironmentInput::capture(&cwd, model, &additional, is_worktree)?;
    environment.model.compatible_provider = input.compatible_provider;
    environment.model.model_overrides = merged["modelOverrides"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| value.as_str().map(|value| (name.clone(), value.to_owned())))
        .collect();
    input.environment = prompt_environment::compute_simple_env_info(&environment);
    input.language = merged["language"].as_str().map(str::to_owned);
    input.output_style = output_styles::load(
        merged["outputStyle"].as_str().unwrap_or("default"),
        &paths,
        &enabled,
        plugin_dirs,
    )?;
    // Build-time/remote feature gates are not invented from environment names.
    // Unsupported proactive/fork/discovery/cache-editing paths remain off.
    let memory = prompt_memory::load(&paths, &enabled, &merged)?;
    if let Some(warning) = memory
        .as_ref()
        .and_then(|memory| memory.migration_warning.as_ref())
    {
        eprintln!("codeness: {warning}");
    }
    let index = memory.as_ref().and_then(|memory| memory.index.clone());
    input.memory = memory.map(|memory| memory.prompt);
    Ok(DefaultPrompt {
        input,
        index,
        environment: Some(environment),
    })
}

/// The main-thread agent a run carries.
///
/// This is the Rust counterpart of legacy `mainThreadAgentDefinition` plus
/// `setMainThreadAgentType` / `setMainLoopModelOverride`
/// (`src/main.tsx:2059-2121`, `sessionRestore.ts:200-242`). It is a value, not
/// process-global state, because one process owns one main thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MainThreadAgentSelection {
    agent_type: Option<String>,
    /// A model or capability tier applies only when the user supplied no `--model`.
    model_override: Option<String>,
    model_tier: Option<model_tiers::ModelTier>,
    effort: Option<String>,
    /// A custom agent's prompt; built-in agents keep the generated prompt, like
    /// legacy's `!isBuiltInAgent` guard.
    system_prompt: Option<String>,
    initial_prompt: Option<String>,
}

/// Resolve `--agent` / the `agent` setting / the resumed session's
/// `agentSetting` in legacy order.
///
/// * A CLI or settings agent always wins over the resumed session.
/// * An unresolvable name falls back to default behavior (legacy only logs it
///   through `logForDebugging`, which is silent without debug).
/// * With no requested agent, the resumed `agentSetting` is restored through
///   [`session::restore_agent_from_session`], including the
///   `no longer available` arm and the model-only-when-unset rule.
fn resolve_main_thread_agent(
    requested_agent: Option<&str>,
    user_model: Option<&str>,
    resumed_agent_setting: Option<&str>,
    active_agents: &[agents::AgentDefinition],
) -> MainThreadAgentSelection {
    if let Some(requested) = requested_agent
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let Some(agent) = active_agents
            .iter()
            .find(|agent| agent.agent_type == requested)
        else {
            return MainThreadAgentSelection::default();
        };
        return MainThreadAgentSelection {
            agent_type: Some(agent.agent_type.clone()),
            model_override: user_model
                .is_none()
                .then_some(agent.model.as_deref())
                .flatten()
                .filter(|model| *model != "inherit")
                .map(ToOwned::to_owned),
            model_tier: agent.model_tier.filter(|_| user_model.is_none()),
            effort: agent.effort.clone(),
            system_prompt: (!agent.is_built_in()).then(|| agent.effective_system_prompt()),
            initial_prompt: agent.initial_prompt.clone(),
        };
    }
    let resumable = active_agents
        .iter()
        .map(|agent| session::ResumableAgent {
            agent_type: &agent.agent_type,
            model: agent.model.as_deref(),
        })
        .collect::<Vec<_>>();
    let restored =
        session::restore_agent_from_session(resumed_agent_setting, None, &resumable, user_model);
    let Some(agent_type) = restored.agent_type else {
        return MainThreadAgentSelection::default();
    };
    let agent = active_agents
        .iter()
        .find(|agent| agent.agent_type == agent_type);
    MainThreadAgentSelection {
        agent_type: Some(agent_type),
        model_override: restored.model_override,
        model_tier: agent
            .and_then(|definition| definition.model_tier)
            .filter(|_| user_model.is_none()),
        effort: agent.and_then(|definition| definition.effort.clone()),
        system_prompt: agent
            .filter(|agent| !agent.is_built_in())
            .map(agents::AgentDefinition::effective_system_prompt),
        initial_prompt: agent.and_then(|agent| agent.initial_prompt.clone()),
    }
}

/// Apply the process-state half of legacy's resume restore.
///
/// Legacy restores `AppState.attribution` and `AppState.todos` while loading a
/// conversation (`src/utils/sessionRestore.ts:99-150`, `:157-168`). Rust's
/// counterparts are the process-global [`commit_attribution::Tracker`] slot and
/// `LocalTools::todo_store`. Each is only written when the loaded session
/// actually carries the state, matching legacy's `length > 0` guards — including
/// the quirk that resuming into a session with no attribution snapshots leaves
/// the previous attribution state in place.
///
/// `restoreSkillStateFromMessages`' invoked-skill map and
/// `restoreAgentFromSession` are NOT applied: Rust has no invoked-skill process
/// state and no main-thread agent type/model-override state. See
/// `session::RestoredSkillState` and `session::restore_agent_from_session` for
/// the audited transforms and the exact consumer gap.
fn apply_restored_session_state(registry: &mut ToolRegistry, session: Option<&Session>) {
    registry.prompt_usage = session
        .and_then(|session| session.metadata.last_prompt_output_usage)
        .unwrap_or_default();
    let Some(session) = session else {
        return;
    };
    let restored = session.restored_session_state();
    if let Some(state) = restored.attribution {
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        commit_attribution::set_tracker(Some(commit_attribution::Tracker {
            state,
            cwd,
            sep: commit_attribution::platform_sep(),
        }));
    }
    if !restored.todos.is_empty() {
        registry.local.todo_store_mut().set_items(restored.todos);
    }
    // `restoreCostStateForSession` + `tokenCountFromLastAPIResponse`: seed the
    // same two process values a live turn leaves behind. Without this a resume
    // reports `Token usage: 0/N` and its first compaction boundary records
    // `preTokens: 0` even though the transcript carries the last response.
    registry.last_input_tokens = input_tokens_from_usage(session.metadata.last_usage.as_ref());
    registry.last_usage.clone_from(&session.metadata.last_usage);
    registry.restored_cost = session.restored_cost_state().cloned();
}

/// Reapply the model/effort/thinking configuration a resumed session last ran
/// with, so `--resume` continues on the same generating settings instead of
/// silently snapping back to the settings/env defaults.
///
/// Legacy never persisted these, so resuming a session created with
/// `--model opus --effort high` re-resolved them from the CURRENT flags and
/// environment — the resumed conversation quietly switched models mid-thread.
/// The four [`session::SessionMetadata`] fields (`model`, `effort_level`,
/// `thinking_mode`, `thinking_budget_tokens`) now carry the values that
/// actually reached the wire, and this function seeds `options` from them.
///
/// Precedence — this is deliberately the SAME shape `resolved_mode` uses for
/// permission mode, and it mirrors `ModelRuntime`'s own ladder
/// (`settings < CLI < env`):
///
/// * An explicit resuming `--model`/`--effort`/`--thinking` still WINS: it is
///   the operator correcting the saved value for this run, and legacy consults
///   it first (`ModelRuntime::with_catalog`'s `options.model` leg,
///   `thinking_from_sources`'s `explicit` arm). Only absent flags are filled.
/// * `--max-thinking-tokens` is left alone when set, for the same reason.
/// * `--effort auto` normalizes to `None` in the parser, so it does NOT count
///   as "explicit" here: the saved level is restored, and the provider-default
///   behavior is the session's own preference, not a per-run override.
///   `CLAUDE_CODE_EFFORT_LEVEL` still outranks the saved level inside
///   `ModelRuntime::request_effort`, so an environment override keeps working.
///
/// Only absent values are filled — the same "the CLI flag outranks the saved
/// session value" rule `resolved_mode` applies for permission mode. The
/// thinking fields are re-read into the registry via
/// `session_thinking`/`thinking_from_sources`, whose `explicit` arm is the
/// restored `--thinking` (or the operator's real flag), so the resolved mode
/// and budget agree with a live startup.
///
/// Called before the `ApiClient`/`ModelRuntime` are built (see the
/// `SessionState::open` call in `run_with_argv`), and a no-op when the resumed
/// session predates the fields or never set them.
/// The effort intent to persist on the session at save time. The resolved
/// wire effort (`registry.effort`) collapses an explicit `auto` to `None`
/// (provider default, nothing sent), indistinguishable from "never set" on
/// resume — the resumed session would re-resolve from settings and unmask
/// a level the user explicitly opted out of. Persist `auto` whenever the
/// effective intent is auto: the env mask, or an auto intent already
/// recorded on the session (seeded at startup from `--effort auto` /
/// resume, and sticky across saves until a concrete level replaces it).
fn persisted_effort_level(
    registry_effort: &Option<String>,
    previously_persisted: Option<&str>,
) -> Option<String> {
    if matches!(
        crate::model_runtime::EffortEnv::from_env(),
        Some(crate::model_runtime::EffortEnv::Auto)
    ) {
        return Some("auto".to_owned());
    }
    match registry_effort {
        Some(level) => Some(level.clone()),
        None if previously_persisted == Some("auto") => Some("auto".to_owned()),
        None => None,
    }
}

fn apply_resumed_runtime_configuration(options: &mut Options, session: Option<&Session>) {
    let Some(session) = session else {
        return;
    };
    let metadata = &session.metadata;
    if options.model.is_none()
        && let Some(model) = metadata.model.as_deref().map(str::trim)
        && !model.is_empty()
    {
        options.model = Some(model.to_owned());
    }
    // The saved value went through the CLI parser once. `auto` is a real
    // saved intent (explicit provider-default masking, persisted by
    // `persisted_effort_level`), distinct from an unset effort, so it
    // restores like any level: downstream it parses back to no wire
    // effort while still masking settings. Re-validate the domain anyway
    // before putting it back on `options.effort`, which `ModelRuntime`
    // trusts as a parseable level.
    if options.effort.is_none()
        && let Some(effort) = metadata.effort_level.as_deref().map(str::trim)
        && let Some(level) = cli_args::cli_effort_level(effort)
    {
        options.effort = Some(level.to_owned());
    }
    // `--thinking` accepts only `enabled`/`adaptive`/`disabled`; a saved mode
    // that somehow fails that domain is ignored rather than aborting the
    // resume (the parser is the sole validator, and this value came off disk
    // rather than argv).
    if options.thinking.is_none()
        && let Some(mode) = metadata.thinking_mode.as_deref().map(str::trim)
        && matches!(mode, "enabled" | "adaptive" | "disabled")
    {
        options.thinking = Some(mode.to_owned());
    }
    if options.max_thinking_tokens.is_none()
        && let Some(budget) = metadata.thinking_budget_tokens
    {
        options.max_thinking_tokens = Some(budget as f64);
    }
}

fn prepare_session_system_prompt_tracks(
    messages: &[Message],
    history: &[RichMessage],
    current: Option<&Session>,
    format: ApiFormat,
    custom: Option<&str>,
) -> Result<(Vec<Message>, Vec<RichMessage>)> {
    let (original, saved_provider) = if let Some(current) = current {
        if !messages
            .iter()
            .map(|message| (&message.role, &message.content))
            .eq(current
                .messages
                .iter()
                .map(|message| (&message.role, &message.content)))
        {
            bail!("session prompt replacement found mismatched saved history");
        }
        (&current.rich_history[..], current.metadata.rich_provider)
    } else {
        (history, None)
    };
    if original.iter().any(|message| {
        message.role == "system"
            && message
                .content
                .iter()
                .any(|block| !matches!(block, api::ContentBlock::Text(_)))
    }) {
        bail!("session prompt replacement requires text-only system history");
    }
    let before = current.map_or(messages, |current| current.messages.as_slice());
    let mut prepared =
        session::replay_history_for_provider(before, original, saved_provider, format)?;
    let all_text = original
        .iter()
        .flat_map(|message| &message.content)
        .all(|block| matches!(block, api::ContentBlock::Text(_)));
    let legacy_unsigned_chat = saved_provider == Some(ApiFormat::Openai)
        && format == ApiFormat::Openai
        && original
            .iter()
            .flat_map(|message| &message.content)
            .all(|block| {
                matches!(
                    block,
                    api::ContentBlock::Text(_) | api::ContentBlock::Reasoning(_)
                )
            });
    if !all_text
        && !legacy_unsigned_chat
        && serde_json::to_value(&prepared)? != serde_json::to_value(original)?
    {
        bail!("session prompt replacement requires aligned rich history");
    }
    let mut replaced: Vec<Message> = messages
        .iter()
        .filter(|message| message.role != "system")
        .cloned()
        .collect();
    prepared.retain(|message| message.role != "system");
    if let Some(custom) = custom {
        replaced.insert(0, Message::system(custom.to_owned()));
        prepared.insert(
            0,
            RichMessage {
                role: "system".to_owned(),
                content: vec![api::ContentBlock::Text(custom.to_owned())],
                is_meta: None,
            },
        );
    }
    let checked =
        session::replay_history_for_provider(&replaced, &prepared, saved_provider, format)?;
    if serde_json::to_value(&checked)? != serde_json::to_value(&prepared)? {
        bail!("session prompt replacement produced unaligned rich history");
    }
    Ok((replaced, prepared))
}

fn configure_session_prompt(
    options: &Options,
    client: &ApiClient,
    registry: &mut ToolRegistry,
    messages: &mut Vec<Message>,
    mut session: Option<&mut Session>,
    plugin_dirs: &[std::path::PathBuf],
    cancel: &api::CancellationToken,
) -> Result<()> {
    // Both `--resume`/`--continue` at startup and the mid-session `/resume`
    // reach this function with the loaded session, so it is the one place the
    // restored process state has to land.
    apply_restored_session_state(registry, session.as_deref());
    let existing = messages.iter().find(|message| message.role == "system");
    let custom = system_prompt(options, existing.map(|message| message.content.as_str()))?;
    let append = if custom.is_some() {
        None
    } else {
        let supplied = prompt_append(options)?;
        let saved = session
            .as_ref()
            .and_then(|session| session.metadata.default_system_prompt_append.clone());
        if let (Some(saved), Some(supplied)) = (&saved, &supplied) {
            if saved != supplied {
                bail!(
                    "cannot apply a new --append-system-prompt to a resumed session; supply --system-prompt to replace its saved base explicitly"
                );
            }
        }
        supplied.or(saved)
    };
    // The Chrome prompt is a startup input, not a `--append-system-prompt`
    // value: legacy merges it into the same local variable AFTER the resume
    // check (`main.tsx:1555-1557`), so it must not trip that check.
    let append = match (custom.is_some(), registry.startup_prompt_append.as_deref()) {
        (false, Some(chrome)) => Some(chrome::merge_chrome_prompt(chrome, append.as_deref())),
        _ => append,
    };
    registry.local.skill_sources_mut().invalidate();
    let prompt = if custom.is_some() {
        None
    } else {
        Some(load_default_prompt(
            options,
            client,
            registry,
            plugin_dirs,
            session
                .as_ref()
                .is_some_and(|session| session.metadata.worktree.is_some()),
        )?)
    };
    let mut context =
        context::ConversationContext::load(options, custom.is_some(), &|| cancel.is_cancelled())?;
    if let Some(index) = prompt.as_ref().and_then(|prompt| prompt.index.as_ref()) {
        context.add_auto_memory(&index.path, &index.content);
    }
    cancel.check()?;
    let (prepared_messages, prepared_history) = prepare_session_system_prompt_tracks(
        messages,
        &registry.history,
        session.as_deref(),
        client.api_format(),
        custom.as_deref(),
    )?;
    cancel.check()?;
    if let Some(session) = session.as_mut() {
        session.messages = prepared_messages.clone();
        session.rich_history = prepared_history.clone();
        session.metadata.default_system_prompt_append = append.clone();
    }
    *messages = prepared_messages;
    registry.history = prepared_history;
    registry.default_prompt_append = append;
    registry.default_prompt = prompt;
    registry.context = context;
    Ok(())
}





























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































fn emit_loaded_instructions(
    registry: &mut ToolRegistry,
    state: &SessionState,
    cancel: &api::CancellationToken,
) -> Result<()> {
    cancel.check()?;
    for event in registry
        .instructions_tracker
        .commit_eager(&registry.context.files, false)
    {
        let mut fields = event.hook_fields();
        fields["session_id"] = serde_json::Value::String(state.runtime_id());
        fields["cwd"] = serde_json::json!(std::env::current_dir()?);
        if let Some(session) = state.session.as_ref() {
            fields["transcript_path"] =
                serde_json::json!(session_transcript_path(state, &session.id));
        }
        // InstructionsLoaded is an audit event. Hook output cannot block the
        // load, inject text, or change a successfully loaded instruction file.
        match run_lifecycle_hook(registry, HookEvent::InstructionsLoaded, fields, cancel) {
            Ok(HookOutcome::Diagnostic { message }) => {
                eprintln!("codeness: InstructionsLoaded hook: {message}");
            }
            Err(error) => {
                cancel.check()?;
                eprintln!("codeness: InstructionsLoaded hook: {error:#}");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Snapshot every hook event from the settings chain, matching legacy's
/// one-time `captureHooksConfigSnapshot` (`src/utils/hooks.ts:2190-2240`).
/// Every `execute*Hooks` entry point reads this same snapshot, so loading only
/// `InstructionsLoaded` here left settings hooks inert for the other events
/// whose runtime wiring already existed.
fn session_settings_hooks(options: &Options) -> Result<(hooks::ProcessHooks, bool)> {
    if options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE") {
        return Ok((hooks::ProcessHooks::new(), false));
    }
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let policy = config::local_policy_sources(&paths);
    let enabled = config::enabled_setting_sources();
    let merged = config::load_settings_with_errors(&paths, &enabled, &policy, None).settings;
    if merged["disableAllHooks"].as_bool() == Some(true) {
        return Ok((hooks::ProcessHooks::new(), false));
    }
    let managed_only = merged["allowManagedHooksOnly"].as_bool() == Some(true);
    let selected = if managed_only {
        config::settings_for_source(&paths, config::SettingSource::Policy, &policy)
            .unwrap_or_else(|| serde_json::json!({}))
    } else {
        merged.clone()
    };
    let mut parsed = hooks::settings_hooks(&selected, &merged)?;
    if !managed_only {
        let project_sources: Vec<_> = enabled
            .iter()
            .copied()
            .filter(|source| {
                matches!(
                    source,
                    config::SettingSource::Project | config::SettingSource::Local
                )
            })
            .collect();
        if !project_sources.is_empty() {
            let project =
                config::load_settings_with_errors(&paths, &project_sources, &policy, None).settings;
            let project_hooks = hooks::settings_hooks(&project, &merged)?;
            parsed.mark_commands_from(&project_hooks, hooks::HookTrustScope::Project);
            let trusted_sources: Vec<_> = enabled
                .iter()
                .copied()
                .filter(|source| {
                    matches!(
                        source,
                        config::SettingSource::User
                            | config::SettingSource::Flag
                            | config::SettingSource::Policy
                    )
                })
                .collect();
            let trusted =
                config::load_settings_with_errors(&paths, &trusted_sources, &policy, None).settings;
            let trusted_hooks = hooks::settings_hooks(&trusted, &merged)?;
            parsed.restore_trusted_commands_from(&trusted_hooks);
        }
    }
    Ok((parsed, !managed_only))
}

fn refresh_prompt_context(
    options: &Options,
    client: &ApiClient,
    registry: &mut ToolRegistry,
    state: &SessionState,
    plugin_dirs: &[std::path::PathBuf],
    cancel: &api::CancellationToken,
    reason: Option<agents::InstructionsLoadReason>,
) -> Result<()> {
    let custom = registry.default_prompt.is_none();
    let mut context =
        context::ConversationContext::load(options, custom, &|| cancel.is_cancelled())?;
    let prompt = if custom {
        None
    } else {
        Some(load_default_prompt(
            options,
            client,
            registry,
            plugin_dirs,
            state
                .session
                .as_ref()
                .is_some_and(|session| session.metadata.worktree.is_some()),
        )?)
    };
    cancel.check()?;
    if let Some(index) = prompt.as_ref().and_then(|prompt| prompt.index.as_ref()) {
        context.add_auto_memory(&index.path, &index.content);
    }
    registry.context = context;
    registry.default_prompt = prompt;
    if let Some(reason) = reason {
        registry.instructions_tracker.reset_eager(reason);
    }
    emit_loaded_instructions(registry, state, cancel)
}






























































































































































































































































































































/// Legacy `ALLOWED_SDK_BETAS` (`src/utils/betas.ts:37`): the only beta
/// header an SDK/CLI caller may pass via `--betas`. The single entry is
/// `CONTEXT_1M_BETA_HEADER` (`src/constants/betas.ts:6`,
/// `'context-1m-2025-08-07'`, the same string `api.rs`'s private
/// `CONTEXT_1M_BETA_HEADER` carries for model betas). This is traced
/// data, not invented: no GrowthBook or server payload supplies this
/// list — `filterAllowedSdkBetas` (`betas.ts:64-87`) reads no GrowthBook
/// value at all, so there is no GrowthBook leg to inject for it.
const ALLOWED_SDK_BETAS: &[&str] = &["context-1m-2025-08-07"];

/// Legacy `filterAllowedSdkBetas` (`src/utils/betas.ts:64-87`,
/// `partitionBetasByAllowlist` at `:43-57`), as a pure function: both
/// external inputs — the allowlist and the Claude.ai subscriber state
/// (`isClaudeAISubscriber()`, `src/utils/auth.ts`) — are injected, so
/// tests never touch process globals or a real credential record, and
/// no allowlist entry is fabricated here.
///
/// Legacy returns `undefined` when the input is absent/empty, when the
/// caller is a subscriber (custom betas are API-key-only), or when no
/// beta survives the allowlist; each disallowed beta and the subscriber
/// case produce one `console.warn` line, returned here as `warnings`
/// for the caller to print. `None` is that `undefined`, and the caller
/// folds it to an empty list for the init envelope.
fn filter_allowed_sdk_betas(
    sdk_betas: &[String],
    allowlist: &[&str],
    is_claude_ai_subscriber: bool,
) -> (Option<Vec<String>>, Vec<String>) {
    if sdk_betas.is_empty() {
        return (None, Vec::new());
    }
    if is_claude_ai_subscriber {
        return (
            None,
            vec![
                "Warning: Custom betas are only available for API key users. Ignoring provided betas."
                    .to_owned(),
            ],
        );
    }
    let mut allowed = Vec::new();
    let mut warnings = Vec::new();
    for beta in sdk_betas {
        if allowlist.contains(&beta.as_str()) {
            allowed.push(beta.clone());
        } else {
            warnings.push(format!(
                "Warning: Beta header '{beta}' is not allowed. Only the following betas are supported: {}",
                allowlist.join(", ")
            ));
        }
    }
    (
        if allowed.is_empty() {
            None
        } else {
            Some(allowed)
        },
        warnings,
    )
}

/// The tool names `system/init` advertises: the session's definitions minus a
/// `ToolSearch` this session cannot execute.
///
/// Legacy hands `buildSystemInitMessage` the same `tools` array the request
/// uses (`QueryEngine.ts:539`), so the advertisement and the request cannot
/// disagree. Rust's registry holds the optimistic set; the request path drops
/// `ToolSearch` through `tool_discovery::request_tools` when
/// `tool_discovery::enabled` is false. `tool_search_executable` is that verdict,
/// and `false` removes the synthetic row here too.
fn system_init_tool_names(
    definitions: &[ToolDefinition],
    tool_search_executable: bool,
) -> Vec<String> {
    definitions
        .iter()
        .filter(|definition| {
            tool_search_executable || definition.name != tools::tool_search::TOOL_SEARCH_TOOL_NAME
        })
        .map(|definition| definition.name.clone())
        .collect()
}































/// Owned `system/init` payload, collected once per process from the live
/// registries and emitted (with a fresh uuid per emission, matching legacy's
/// per-query `randomUUID`) after each turn's input parses. Fields are owned
/// because the emission sites outlive the collection site (the stream-input
/// loop borrows it across iterations).
struct SystemInitFacts {
    tools: Vec<String>,
    mcp: Vec<(String, String)>,
    model: String,
    permission_mode: permissions::PermissionMode,
    slash_commands: Vec<String>,
    api_key_source: &'static str,
    /// Legacy `getSdkBetas()` (`src/utils/messages/systemInit.ts:73`), which
    /// carries the `--betas` list stored by `setSdkBetas` at startup
    /// (`src/main.tsx:2691`) AFTER `filterAllowedSdkBetas` (`src/utils/betas.ts:64-87`)
    /// applied its allowlist + subscriber filtering. `collect` runs that
    /// filter — see [`filter_allowed_sdk_betas`] — so the envelope no
    /// longer echoes the raw flag values.
    ///
    /// `None` is legacy's `undefined`, and `JSON.stringify` OMITS an
    /// undefined property: a run without `--betas` has no `betas` key at all
    /// in `system/init` (PROTO-010 measured Rust's redundant `betas: []`).
    /// The emission side skips the key for `None` rather than serialising an
    /// empty array.
    betas: Option<Vec<String>>,
    cwd: String,
    session_id: String,
    agents: Vec<String>,
    skills: Vec<String>,
    plugins: Vec<(String, String)>,
    output_style: String,
    /// `commands[]` for the SDK `initialize` control response
    /// (`print.ts:4454-4460`). The `system/init` envelope sends names only;
    /// this carries the descriptions the control response requires.
    sdk_commands: Vec<crate::structured_io::SdkCommandInfo>,
    /// `agents[]` (`print.ts:4461-4466`), from the same roster the `Agent`
    /// tool dispatches against.
    sdk_agents: Vec<crate::structured_io::SdkAgentInfo>,
    /// `models[]` (`print.ts:1195-1219`), from the live model picker catalog.
    sdk_models: Vec<crate::structured_io::SdkModelInfo>,
    /// `account` (`print.ts:4470-4480`); empty on providers with no legacy
    /// `getAPIProvider()` value.
    sdk_account: crate::auth::SdkAccountInformation,
    /// `available_output_styles` (`print.ts:4468`), legacy key order.
    available_output_styles: Vec<String>,
}

/// The command-facing part of `system/init` and SDK `initialize`. Kept as one
/// production collector so the slash-name and SDK-description projections use
/// the same disabled-command gate and discovered catalog.
struct SystemInitCommandFacts {
    slash_commands: Vec<String>,
    sdk_commands: Vec<crate::structured_io::SdkCommandInfo>,
    skills: Vec<String>,
}

impl SystemInitCommandFacts {
    fn collect(
        options: &cli_args::Options,
        project: &std::path::Path,
        plugin_dirs: &[std::path::PathBuf],
    ) -> Self {
        // Disabled init discovery keeps the regular built-ins except the
        // headless-only context-search compatibility command. The registry
        // projection removes that command, Markdown commands, bundled skills
        // and plugin skills from both init-facing command lists.
        let command_catalog = command_registry::slash_surface_catalog_with_plugins(
            project,
            plugin_dirs,
            options.disable_slash_commands,
        );

        let discovery = output::system_init_discovery_with_disabled_commands(
            project,
            options.disable_slash_commands,
        );
        let slash_commands = if options.print {
            discovery.slash_commands
        } else {
            command_catalog
                .iter()
                .map(|command| command.name.clone())
                .collect()
        };

        // The SDK initialize catalog mirrors the same command surface.
        let sdk_commands: Vec<crate::structured_io::SdkCommandInfo> = command_catalog
            .iter()
            .filter(|command| !options.print || slash::headless_allows(&command.name))
            .map(crate::structured_io::SdkCommandInfo::from_discovered)
            .collect();

        Self {
            slash_commands,
            sdk_commands,
            skills: discovery.skills,
        }
    }
}

impl SystemInitFacts {
    #[allow(clippy::too_many_arguments)]
    fn collect(
        options: &cli_args::Options,
        registry: &ToolRegistry,
        client: &ApiClient,
        session_state: &SessionState,
        plugin_dirs: &[std::path::PathBuf],
        settings: &Settings,
        sandbox_paths: &config::SettingsPaths,
        sandbox_merged: &serde_json::Value,
        active_agents: &[crate::agents::AgentDefinition],
        models: &model_runtime::ModelRuntime,
        permissions: &permissions::Permissions,
    ) -> Result<Self> {
        let cwd_path = std::env::current_dir()?;
        // legacy isBareMode: flag OR env, both folded the same way at the
        // existing bare checks above.
        let bare = options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE");
        // Legacy's apiKeySource is the RUNTIME source string of
        // getAnthropicApiKeyWithSource (auth.ts:209-213) — probe-pinned, see
        // docs/rust-rewrite/SYSTEM_INIT_WIRING.md. It is an Anthropic-only
        // fact: a native OpenAI/Gemini run authenticates from that provider's
        // key, so consulting (and potentially CI-throwing from) the Anthropic
        // resolver described an account the run does not use. Report "none"
        // for those providers, the same way `sdk_account_information` does.
        let api_key_source = if client.provider() == crate::api::ProviderKind::Anthropic {
            auth::anthropic_api_key_with_source(bare, options.print, sandbox_paths)?.source
        } else {
            "none"
        };
        let session_id = session_state.runtime_id();
        // PROTO-010: `system/init.tools` must be the same list the request
        // carries. `definitions` is the optimistic advertisement —
        // `isToolSearchEnabledOptimistic()` appends `ToolSearch`
        // (`src/tools.ts:249`) — while the request path narrows once more with
        // `tool_discovery::request_tools`, which drops `ToolSearch` when
        // `tool_discovery::enabled` is false (the loopback/custom endpoint of
        // the probe cell — `!client.is_first_party_endpoint()`, no deferrable
        // tool in the pool, a blanket deny, or a haiku/unsupported provider).
        // R2-C fixed the request half; advertising a tool the session cannot
        // execute left init at 20 vs legacy's 19. Re-measured on the loopback
        // cell: legacy 19, Rust 20 before this gate.
        let tool_search_executable = tool_discovery::enabled(
            client,
            &registry.definitions,
            &registry.deferred_tools,
            permissions,
        );
        let tools = system_init_tool_names(&registry.definitions, tool_search_executable);
        let agents = registry.local.agent_type_names();
        // The userInvocable !== false filters of systemInit.ts:69-71/:77-79:
        // catalog entries carry no such flag (skills are pre-filtered at
        // discovery, command_registry.rs:1092), skills keep theirs.
        // Legacy's headless print path shrinks the advertised surface to the 15
        // commands it also executes; interactive init keeps the complete
        // catalog except for commands removed by --disable-slash-commands.
        let command_facts = SystemInitCommandFacts::collect(options, &cwd_path, plugin_dirs);
        // Legacy `skills` is `getSlashCommandToolSkills(cwd)` filtered again by
        // `userInvocable !== false` (`systemInit.ts:77-79`). That list is
        // `getCommands(cwd)` → `loadAllCommands` order, whose prompt-command
        // prefix is `[...bundledSkills, ...builtinPluginSkills,
        // ...skillDirCommands, ...]` (`commands.ts:457-477`) and whose filter
        // keeps `loadedFrom` `bundled`/`skills`/`plugin` entries that have a
        // description or `whenToUse` (`commands.ts:594-611`).
        //
        // Rust's bundled registry is exactly legacy's registration order, and
        // `init_bundled_skills` has already dropped the ant-only/gated
        // definitions, so the non-ant set is `update-config`,
        // `keybindings-help`, `debug`, `simplify`, `batch`; the user-invocable
        // gate removes `keybindings-help` (its `isEnabled` is also false),
        // leaving the measured `[update-config, debug, simplify, batch]`.
        //
        // Plugin skills (`loadedFrom: 'plugin'`) are NOT covered here: Rust
        // discovers them under `command_registry` for the slash catalog, not
        // through `skills::discover`'s roots. The measured probe has no
        // plugins enabled, so this does not change its bytes; a later lane
        // that wires plugin skills into the init surface must append them
        // here.
        let skills = command_facts.skills;
        // Live-registry machine states; the wire `status` is legacy's
        // client.type enum (connected/needs-auth/disabled), NOT
        // status_text()'s user wording. Pending/failed are connect-attempt
        // states the Rust registry never records; init rides the settled
        // list, which is the honest state.
        let guard = registry
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mcp: Vec<(String, String)> = guard
            .server_names()
            .into_iter()
            .map(|name| (name, "connected".to_owned()))
            .chain(
                guard
                    .needs_auth_servers()
                    .into_iter()
                    .map(|name| (name, "needs-auth".to_owned())),
            )
            .chain(
                guard
                    .disabled_servers()
                    .into_iter()
                    .map(|(name, _)| (name, "disabled".to_owned())),
            )
            .collect();
        drop(guard);
        // Legacy `plugins` is loadAllPluginsCacheOnly().enabled
        // (QueryEngine.ts:534-549): installed+enabled with cache paths; the
        // store key is the `name@marketplace` id itself. A read failure
        // yields [] — cache-only never blocks the first turn.
        let plugins: Vec<(String, String)> = plugins::load_installed_plugins(&settings.config_dir)
            .ok()
            .map(|installed| {
                let enabled = plugins::enabled_plugin_ids(&settings.config_dir).unwrap_or_default();
                installed
                    .plugins
                    .iter()
                    .filter(|(id, _)| enabled.contains(*id))
                    .map(|(id, entries)| {
                        let path = entries
                            .first()
                            .map(|entry| entry.install_path.display().to_string())
                            .unwrap_or_default();
                        (id.clone(), path)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // The init envelope reports the SAME resolved mode the session runs
        // with (legacy: one `initialPermissionModeFromCLI` result feeds the
        // context AND the system/init message). Re-resolving here from the same
        // merged settings is a pure function, so the two cannot disagree.
        let permission_mode = resolve_permission_mode(options, sandbox_merged, false)?.mode;
        // filterAllowedSdkBetas (main.tsx:2691): the subscriber leg is
        // the stored-credential scope check, the same Rust source
        // api.rs/retry.rs use for isClaudeAISubscriber; the allowlist
        // is the traced ALLOWED_SDK_BETAS constant above. Legacy's
        // console.warn lines go to stderr.
        let (betas, beta_warnings) = filter_allowed_sdk_betas(
            &options.betas,
            ALLOWED_SDK_BETAS,
            auth::stored_subscriber_flags_from_process().0,
        );
        for warning in &beta_warnings {
            eprintln!("{warning}");
        }
        // The SDK `initialize` response (`print.ts:4453-4490`) is assembled
        // here because this is the only place that holds the live roster,
        // model catalog, command catalog, settings paths and plugin dirs at
        // the same instant. The `system/init` envelope and this response share
        // the session facts above, so they cannot disagree.
        let sdk_agents = active_agents
            .iter()
            .map(crate::structured_io::SdkAgentInfo::from_definition)
            .collect();
        let sdk_models = models
            .catalog(options, client)?
            .options
            .iter()
            .map(crate::structured_io::SdkModelInfo::from_picker_option)
            .collect();
        // `getAccountInformation()` returns undefined rather than throwing on a
        // provider with no legacy value; an auth read failure has the same
        // user-visible shape, so the response stays well-formed with an empty
        // account instead of failing the whole initialize.
        let sdk_account =
            auth::sdk_account_information(client.provider(), bare, options.print, sandbox_paths)
                .unwrap_or_default();
        let available_output_styles = output_styles::available_names(
            sandbox_paths,
            &config::SettingSource::ALL,
            plugin_dirs,
            config::home_dir().as_deref(),
        )
        .unwrap_or_default();
        Ok(Self {
            tools,
            mcp,
            model: client.model(),
            permission_mode,
            slash_commands: command_facts.slash_commands,
            api_key_source,
            betas,
            cwd: cwd_path.display().to_string(),
            session_id,
            agents,
            skills,
            plugins,
            output_style: sandbox_merged
                .get("outputStyle")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("default")
                .to_owned(),
            sdk_commands: command_facts.sdk_commands,
            sdk_agents,
            sdk_models,
            sdk_account,
            available_output_styles,
        })
    }

    fn emit(&self, writer: &OutputWriter) {
        let mcp: Vec<output::InitMcpServer<'_>> = self
            .mcp
            .iter()
            .map(|(name, status)| output::InitMcpServer { name, status })
            .collect();
        let plugins: Vec<output::InitPlugin<'_>> = self
            .plugins
            .iter()
            .map(|(id, path)| output::InitPlugin {
                name: id.split_once('@').map_or(id.as_str(), |(head, _)| head),
                path,
                source: Some(id.as_str()),
            })
            .collect();
        let uuid = api::new_uuid();
        // Bound before the literal: `legacy_version()` returns an owned String,
        // and a `&` to a temporary inside the struct expression would be
        // dropped at the end of this statement, leaving `inputs` dangling.
        let claude_code_version = bootstrap::legacy_version();
        let inputs = output::SystemInitInputs {
            tools: &self.tools,
            mcp_servers: &mcp,
            model: &self.model,
            permission_mode: self.permission_mode,
            slash_commands: &self.slash_commands,
            api_key_source: self.api_key_source,
            // getSdkBetas (systemInit.ts:73): the --betas flag stored at
            // startup (main.tsx:2691 setSdkBetas), carried in options.betas.
            // None means the key is omitted on the wire, as JSON.stringify
            // omits an undefined value; Some(empty) cannot reach here because
            // filterAllowedSdkBetas returns undefined rather than [].
            betas: self.betas.as_deref(),
            cwd: &self.cwd,
            session_id: &self.session_id,
            agents: &self.agents,
            skills: &self.skills,
            plugins: &plugins,
            // Legacy's systemInit.ts:74 sends `MACRO.VERSION`, which is
            // `pkg.legacyVersion ?? pkg.version` (bootstrapMacro.ts:14) —
            // `0.1.0-legacy`, NOT the Cargo version. The bare
            // `env!("CARGO_PKG_VERSION")` here agreed with the --version label
            // only while that label was also Cargo-sourced; lane J's
            // bootstrap::legacy_version is now the single accessor for both, so
            // the envelope and the flag cannot disagree after a bump.
            claude_code_version: &claude_code_version,
            output_style: &self.output_style,
            // systemInit.ts:94 always assigns; the entitlement/cooldown
            // machinery does not exist in this port, so `off` is legacy's
            // no-fast-mode resolution (fastMode.ts:323-334), not a guess.
            fast_mode_state: Some("off"),
            uuid: &uuid,
        };
        // Best-effort BY DESIGN: legacy's init write into a closed pipe
        // cannot throw (Node stdout.write returns false), and the provider
        // error must stay primary when stdout is gone
        // (public_chain_fixture::provider_stream_error_is_primary_when_stdout_is_closed).
        let _ = writer.write_system_init_stdout(&inputs);
    }
}

#[cfg(test)]
mod system_init_command_facts_tests {
    use super::*;
    use std::path::Path;

    fn options(disable_slash_commands: bool) -> cli_args::Options {
        if disable_slash_commands {
            <cli_args::Options as clap::Parser>::try_parse_from([
                "codeness",
                "--disable-slash-commands",
            ])
            .unwrap()
        } else {
            <cli_args::Options as clap::Parser>::try_parse_from(["codeness"]).unwrap()
        }
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn interactive_init_catalog_gates_discovered_commands_and_keeps_context_search_consistent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let codeness_home = root.join("codeness-home");
        let legacy_home = root.join("legacy-home");
        let home = root.join("home");
        let managed = root.join("managed");
        let project = root.join("project");
        let plugin = root.join("plugins").join("catalog-fixture");
        std::fs::create_dir_all(&project).unwrap();
        write(
            &project.join(".claude/commands/catalog-markdown.md"),
            "---\ndescription: Project markdown command\n---\nRun the test command.\n",
        );
        write(
            &plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"catalog-fixture","skills":"./skills"}"#,
        );
        write(
            &plugin.join("skills/plugin-skill/SKILL.md"),
            "---\nname: plugin-skill\ndescription: Plugin skill for catalog test\n---\nPlugin skill body.\n",
        );

        let _env = env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_CONFIG_DIR", codeness_home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", legacy_home.to_str().unwrap()),
            ("USERPROFILE", home.to_str().unwrap()),
            ("USER_TYPE", "ant"),
            (
                "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
                managed.to_str().unwrap(),
            ),
        ]);
        let plugin_dirs = [plugin];

        // Exercise the catalog collector used directly by SystemInitFacts::collect,
        // including its real Markdown and plugin discovery inputs.
        let enabled = SystemInitCommandFacts::collect(&options(false), &project, &plugin_dirs);
        for name in [
            "catalog-markdown",
            "catalog-fixture:plugin-skill",
            "context-search",
        ] {
            assert!(
                enabled
                    .slash_commands
                    .iter()
                    .any(|entry| entry.as_str() == name),
                "{name}"
            );
            assert!(
                enabled
                    .sdk_commands
                    .iter()
                    .any(|entry| entry.name.as_str() == name),
                "{name}"
            );
        }
        assert!(
            enabled
                .slash_commands
                .iter()
                .any(|entry| entry.as_str() == "help")
        );
        assert!(
            enabled
                .sdk_commands
                .iter()
                .any(|entry| entry.name.as_str() == "help")
        );

        let disabled = SystemInitCommandFacts::collect(&options(true), &project, &plugin_dirs);
        for name in [
            "catalog-markdown",
            "catalog-fixture:plugin-skill",
            "context-search",
        ] {
            assert!(
                !disabled
                    .slash_commands
                    .iter()
                    .any(|entry| entry.as_str() == name),
                "{name}"
            );
            assert!(
                !disabled
                    .sdk_commands
                    .iter()
                    .any(|entry| entry.name.as_str() == name),
                "{name}"
            );
        }
        assert!(
            disabled
                .slash_commands
                .iter()
                .any(|entry| entry.as_str() == "help")
        );
        assert!(
            disabled
                .sdk_commands
                .iter()
                .any(|entry| entry.name.as_str() == "help")
        );
        assert!(disabled.skills.is_empty());
    }
}

/// Render an error that ended a run or a command for the print and TUI
/// surfaces.
///
/// A provider transport failure is the one error legacy formats before
/// showing: `${API_ERROR_MESSAGE_PREFIX}: ${formatAPIError(error)}`
/// (`src/services/api/errors.ts:926-939`). Everything else keeps this port's
/// existing `{error:#}` rendering, so unrelated diagnostics are unchanged.
pub(crate) fn render_run_error(error: &anyhow::Error) -> String {
    // Only a top-level transport failure is one of legacy's API-error objects.
    // A transport failure wrapped in stream context (`non-streaming fallback
    // failed after stream error: provider SSE error: …`) must keep the chain:
    // collapsing it to `API Error: Unable to connect …` loses the provider's
    // own words and the reason the turn failed.
    // `anyhow::Error::downcast_ref` follows context layers, so a type test
    // alone cannot tell a standalone failure from one wrapped in stream
    // context. Only a one-element chain is legacy's bare API error; anything
    // longer keeps its diagnostics (`{error:#}` includes the inner Display).
    if error.chain().count() > 1 {
        return format!("{error:#}");
    }
    match api::legacy_api_error_text_from_error(error) {
        Some(text) => text,
        None => format!("{error:#}"),
    }
}

/// The `OutputTransaction`/caller variant of [`render_run_error`]: replace a
/// transport failure with its legacy sentence so the terminal envelope, the
/// returned error and stderr agree. Non-provider errors are returned untouched
/// with their chain intact.
fn render_provider_failure(error: anyhow::Error) -> anyhow::Error {
    if error.chain().count() > 1 {
        return error;
    }
    match api::legacy_api_error_text_from_error(&error) {
        Some(text) => anyhow::anyhow!("{text}"),
        None => error,
    }
}




























































































































































fn write_failure_preserving_root(writer: &OutputWriter, error: anyhow::Error) -> anyhow::Error {
    match writer.write_failure_stdout(&render_run_error(&error)) {
        Ok(()) => error,
        Err(output) => {
            anyhow::anyhow!("{error:#}; stream-json error envelope write failed: {output:#}")
        }
    }
}

/// The `--sdk-url` print loop: prompts arrive from the SDK socket and every
/// output frame leaves through the same socket.
///
/// This is `runHeadlessStreaming`'s I/O half (`src/cli/print.ts:5202-5232` +
/// `remoteIO.ts`): `PrintIo` builds `RemoteIo` over the tungstenite-backed
/// `WebSocketTransport`, `OutputWriter::with_sink` routes the formatter output
/// into [`print_io::RemoteMessageSink`], and the loop drives
/// `RemoteIo::next_message` in place of `read_prompt`/`stdin_lines`.
///
/// Stdin is still pumped when it is not a terminal, matching legacy's
/// `getInputPrompt` stream-json arm
/// (`src/main.tsx:867-869` returns `process.stdin`) and RemoteIO's
/// initial-prompt pump (`remoteIO.ts:201-214`). The pump runs on a thread, so
/// an SDK host that leaves stdin open cannot block the socket loop.
#[allow(clippy::too_many_arguments)]
/// The worktree half of `print.ts:4435-4448`: each `hookCallbackIds` entry
/// under `request.hooks.WorktreeCreate` / `WorktreeRemove` becomes a callback
/// that sends `hook_callback` over the SDK transport (`structuredIO.ts:661-689`).
/// The first id per event is used because [`hooks::ProcessHooks`] carries one
/// slot per event; legacy's first-successful-output rule makes later ids
/// unreachable for `WorktreeCreate` whenever the first answers.
fn register_sdk_worktree_hook_callbacks(
    request: &serde_json::Value,
    remote: &std::sync::Weak<
        std::sync::Mutex<
            crate::structured_io::RemoteIo<crate::remote_transport::WebSocketTransport>,
        >,
    >,
) {
    let first_id = |event: &str| -> Option<String> {
        request
            .get("hooks")?
            .get(event)?
            .as_array()?
            .iter()
            .filter_map(|matcher| matcher.get("hookCallbackIds")?.as_array())
            .flatten()
            .find_map(|id| id.as_str().map(str::to_owned))
    };
    let call = |remote: &std::sync::Weak<
        std::sync::Mutex<
            crate::structured_io::RemoteIo<crate::remote_transport::WebSocketTransport>,
        >,
    >,
                id: &str,
                input: &serde_json::Value|
     -> Result<serde_json::Value> {
        let remote = remote
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("SDK transport closed"))?;
        let mut remote = remote
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(remote.call_hook_callback(id, input.clone(), None, None))
    };
    let create = first_id("WorktreeCreate").map(|id| {
        let remote = remote.clone();
        Arc::new(move |input: &serde_json::Value| call(&remote, &id, input))
            as hooks::WorktreeCreateHookCallback
    });
    let remove = first_id("WorktreeRemove").map(|id| {
        let remote = remote.clone();
        Arc::new(move |input: &serde_json::Value| call(&remote, &id, input).map(|_| ()))
            as hooks::WorktreeRemoveHookCallback
    });
    hooks::register_worktree_hook_callbacks(create, remove);
}

fn run_sdk_remote(
    client: &mut ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &mut OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
    init_facts: Option<&SystemInitFacts>,
    replay_user_messages: bool,
    url: &str,
    debug_mode: bool,
) -> Result<()> {
    let env: Arc<dyn crate::structured_io::RemoteIoEnvironment> =
        Arc::new(print_io::ProcessRemoteIoEnvironment::current(debug_mode));
    let session_id = state.session.as_ref().map(|session| session.id.clone());
    let remote = print_io::build_remote_io(
        url,
        env,
        session_id,
        &crate::bridge_repl::PollIntervalConfig::default(),
        None,
        replay_user_messages,
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    let remote = Arc::new(std::sync::Mutex::new(remote));
    // The SDK `initialize` control response (`print.ts:4336-4520`). Legacy
    // answers it from the live registries; the startup facts carry the same
    // command catalog, agent roster, model catalog, account and output-style
    // names. Without this callback `StructuredIo` answers `{}`, which an SDK
    // client cannot use to discover commands or models.
    let data = init_facts.map(|facts| crate::structured_io::SdkInitializeData {
        commands: facts.sdk_commands.clone(),
        agents: facts.sdk_agents.clone(),
        output_style: facts.output_style.clone(),
        available_output_styles: facts.available_output_styles.clone(),
        models: facts.sdk_models.clone(),
        account: facts.sdk_account.clone(),
        pid: std::process::id(),
        // `print.ts:4484-4490` emits the key only when fast mode is both
        // enabled and available. This build exposes no such predicate to
        // the SDK path, so the honest shape is the omitted key.
        fast_mode_state: None,
    });
    {
        // `print.ts:4435-4448`: `request.hooks` maps each event's matchers to
        // `createHookCallback(callbackId, timeout)` and registers them. This
        // port's registered-callback consumers are the two worktree arms, so
        // those are the events installed here; the handle is weak because the
        // closure lives inside the `RemoteIo` it calls back into.
        let weak = Arc::downgrade(&remote);
        remote
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .structured()
            .set_on_initialize(move |request| {
                register_sdk_worktree_hook_callbacks(request, &weak);
                data.as_ref()
                    .map(|data| Ok(crate::structured_io::sdk_initialize_body(data)))
            });
    }
    writer.install_sink(Box::new(print_io::RemoteMessageSink::new(Arc::clone(
        &remote,
    ))));
    // `getInputPrompt` returns `process.stdin` for stream-json on a pipe; a
    // terminal yields the argv prompt instead, so only the pipe is pumped.
    let stdin_chunks = (!io::stdin().is_terminal()).then(stdin_lines);
    loop {
        if shutdown.requested() {
            break;
        }
        if let Some(rx) = &stdin_chunks {
            while let Ok(Ok(line)) = rx.try_recv() {
                if line.is_empty() {
                    continue;
                }
                let chunk = line.strip_suffix('\n').unwrap_or(&line);
                remote
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .structured()
                    .feed_input(&format!("{chunk}\n"));
            }
        }
        let next = remote
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .next_message();
        match next {
            Ok(Some(value)) => {
                // Keep-alive frames are transport bookkeeping, filtered before
                // they reach a client UI (`structuredIO.ts` does the same).
                if matches!(
                    value.get("type").and_then(serde_json::Value::as_str),
                    Some("keep_alive" | "ping")
                ) {
                    continue;
                }
                // Control frames are protocol traffic, not prompts. Legacy
                // reads them in the same for-await that yields prompts
                // (`print.ts:2816-2830`) and answers each one; `end_session`
                // then leaves that loop. Sending them to `stream_prompt`
                // instead made every `interrupt` fatal ("unsupported
                // stream-json input type").
                if value.get("type").and_then(serde_json::Value::as_str) == Some("control_request")
                {
                    let mut remote = remote
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let route = match remote.dispatch_control_request(&value) {
                        Ok(route) => route,
                        Err(error) => {
                            return Err(write_failure_preserving_root(
                                writer,
                                anyhow::anyhow!("{error}"),
                            ));
                        }
                    };
                    let end_session = matches!(
                        route,
                        crate::structured_io::ControlRoute::Handled("end_session")
                    );
                    drop(remote);
                    // `abortController.abort()` has nothing to abort between
                    // turns, so only `end_session` changes the loop's fate.
                    if end_session {
                        break;
                    }
                    continue;
                }
                let prompt = match stream_frame_prompt(
                    &value,
                    messages,
                    registry,
                    writer,
                    replay_user_messages,
                ) {
                    Ok(Some(prompt)) => prompt,
                    Ok(None) => continue,
                    Err(error) => return Err(write_failure_preserving_root(writer, error)),
                };
                if prompt.is_empty() {
                    continue;
                }
                // Query yields init before it yields the turn
                // (`QueryEngine.ts:540-551`), and a bad frame emits nothing.
                if let Some(facts) = init_facts {
                    facts.emit(writer);
                }
                if replay_user_messages {
                    writer.write_message_stdout(&StructuredMessage::User {
                        content: vec![serde_json::json!({"type": "text", "text": prompt})],
                        metadata: output_metadata(state, None),
                    })?;
                }
                ask_with_cancel_and_sdk_permission(
                    client,
                    messages,
                    state,
                    writer,
                    registry,
                    permissions,
                    &prompt,
                    Some(shutdown),
                    queue,
                    Some(&remote),
                    None,
                    None,
                )?;
            }
            // The transport ended (`inputStream.end()` in legacy): the socket
            // loop is done.
            Ok(None) => break,
            // `remoteIO.ts` serves a PassThrough: no block yet is idleness, not
            // EOF, so the adapter reports `WouldBlock`.
            Err(crate::structured_io::StructuredIoError::Io(error))
                if error.kind() == io::ErrorKind::WouldBlock =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                return Err(write_failure_preserving_root(
                    writer,
                    anyhow::anyhow!("{error}"),
                ));
            }
        }
    }
    Ok(())
}

/// Write-only `IoTransport` for the stdin stream-json loop. The loop reads
/// stdin itself, so only [`StructuredIo::dispatch_control_request`]'s response
/// half is used; it goes to stdout like every other frame on this path.
struct StdoutControlTransport;

impl crate::structured_io::IoTransport for StdoutControlTransport {
    fn read_line(&mut self) -> io::Result<Option<String>> {
        Ok(None)
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        use io::Write as _;
        let mut out = io::stdout().lock();
        out.write_all(line.as_bytes())?;
        out.write_all(b"\n")?;
        out.flush()
    }

    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn run_stream_input(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    shutdown: &lifecycle::ShutdownController,
    replay_user_messages: bool,
    init_facts: Option<&SystemInitFacts>,
    queue: &TurnQueue,
) -> Result<()> {
    // Control frames are protocol traffic, not prompts. Legacy reads them in
    // the same for-await that yields prompts (`print.ts:2830-2960`) and routes
    // each one through `structuredIO.handleControlRequest`; this path keeps
    // only the stdin half of that loop, so a small `StructuredIo` over stdout
    // supplies the same dispatcher the `--sdk-url` loop uses
    // (`run_sdk_remote`). `initialize` gets the catalog bodies the SDK path
    // builds; without a remote there are no hook callbacks to register.
    let mut control = crate::structured_io::StructuredIo::new(StdoutControlTransport, false);
    let initialize_data = init_facts.map(|facts| crate::structured_io::SdkInitializeData {
        commands: facts.sdk_commands.clone(),
        agents: facts.sdk_agents.clone(),
        output_style: facts.output_style.clone(),
        available_output_styles: facts.available_output_styles.clone(),
        models: facts.sdk_models.clone(),
        account: facts.sdk_account.clone(),
        pid: std::process::id(),
        fast_mode_state: None,
    });
    control.set_on_initialize(move |_request| {
        initialize_data
            .as_ref()
            .map(|data| Ok(crate::structured_io::sdk_initialize_body(data)))
    });
    let rx = stdin_lines();
    loop {
        let line = match next_stdin_line(&rx, shutdown) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(error) => {
                return Err(write_failure_preserving_root(writer, error));
            }
        };
        let value: serde_json::Value =
            match serde_json::from_str(line.trim()).context("invalid stream-json input line") {
                Ok(value) => value,
                Err(error) => return Err(write_failure_preserving_root(writer, error)),
            };
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("keep_alive" | "ping") => continue,
            Some("control_request") => {
                let route = match control.dispatch_control_request(&value) {
                    Ok(route) => route,
                    Err(error) => {
                        return Err(write_failure_preserving_root(
                            writer,
                            anyhow::anyhow!("{error}"),
                        ));
                    }
                };
                // No turn is in flight between reads, so `interrupt` has
                // nothing to abort; `dispatch` still acknowledges it. Only
                // `end_session` changes the loop's fate, mirroring the
                // `--sdk-url` loop.
                if matches!(
                    route,
                    crate::structured_io::ControlRoute::Handled("end_session")
                ) {
                    break;
                }
                continue;
            }
            _ => {}
        }
        let prompt =
            match stream_frame_prompt(&value, messages, registry, writer, replay_user_messages) {
                Ok(Some(prompt)) => prompt,
                Ok(None) => continue,
                Err(error) => {
                    return Err(write_failure_preserving_root(writer, error));
                }
            };
        // Query yields init before it yields the replayed user message
        // (QueryEngine.ts:540 vs the replayUserMessages yields below it in
        // the generator), so a broken line emits nothing and an accepted
        // one re-runs the whole init (fresh registries per turn).
        if let Some(facts) = init_facts {
            facts.emit(writer);
        }
        if replay_user_messages {
            writer.write_message_stdout(&StructuredMessage::User {
                content: vec![serde_json::json!({"type": "text", "text": prompt})],
                metadata: output_metadata(state, None),
            })?;
        }
        ask(
            client,
            messages,
            state,
            writer,
            registry,
            permissions,
            &prompt,
            shutdown,
            queue,
        )?;
    }
    Ok(())
}

/// `createSyntheticUserCaveatMessage` (`src/utils/messages.ts:566-573`): the
/// `isMeta` turn that keeps the model from answering a local command. The
/// Rust `Message` has no `isMeta` field, so the caveat is a plain user turn;
/// the tag is the part the model reads.
const LOCAL_COMMAND_CAVEAT: &str = "<local-command-caveat>Caveat: The messages below were generated by the user while running local commands. DO NOT respond to these messages or otherwise consider them in your response unless the user explicitly asks you to.</local-command-caveat>";

/// The `'stdio'` permission-prompt strategy (`print.ts:801-806`,
/// `:4273-4275`) is forced by `--sdk-url`. `run_sdk_remote` always hands its
/// shared socket to the turn loop, so this sentence is now the defensive
/// missing-handle fallback: a would-ask call refuses by name instead of silently
/// taking the no-terminal path (which would render an ask the SDK host never
/// sees). The live round-trip is
/// `tool_loop::dispatch_call_via_sdk_permission`.
const SDK_STDIO_PERMISSION_REFUSAL: &str = "Error: --sdk-url forces the 'stdio' permission prompt, but prompt-tool routing over the SDK transport is not wired; the tool call was not executed";

/// `escapeXml` (`src/utils/xml.ts:6-8`): `&`, `<`, `>`.
fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `getModeFromInput`/`getValueFromInput` (`components/PromptInput/inputModes`):
/// one leading `!` selects bash mode and is stripped; a second `!` is content.
fn bash_mode_command(input: &str) -> Option<&str> {
    input.strip_prefix('!')
}

/// `formatCommandInputTags` (`src/utils/messages.ts:576-583`) for a local
/// slash command. `None` for anything that is not a `/name [args]` submission.
fn local_command_input_message(command: &str) -> Option<String> {
    let rest = command.trim().strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or_default().trim();
    if name.is_empty() {
        return None;
    }
    let arguments = parts.next().unwrap_or_default().trim();
    Some(format!(
        "<command-name>/{name}</command-name>\n            <command-message>{name}</command-message>\n            <command-args>{arguments}</command-args>"
    ))
}

/// Persist one local slash command the way legacy's `shouldQuery: false` path
/// does: a meta caveat, the `<command-name>` breadcrumb, and (when the handler
/// returned text) `<local-command-stdout>`.
///
/// The turns go into the persisted transcript track only: `rich_history` is
/// what the legacy JSONL mirror writes and what `Session::list` / the resume
/// picker project. They deliberately do NOT enter `messages`, which is the
/// provider request history. Legacy marks the caveat `isMeta` and
/// `local-command-stdout` as a system/display row, so a later model request
/// must not see local command output as user-authored context.
fn record_local_command(
    command: &str,
    output: Option<&str>,
    messages: &[Message],
    registry: &mut ToolRegistry,
    state: &mut SessionState,
) -> Result<()> {
    let Some(input_message) = local_command_input_message(command) else {
        return Ok(());
    };
    let output_message = output
        .filter(|text| !text.trim().is_empty())
        .map(|text| format!("<local-command-stdout>{text}</local-command-stdout>"));

    let previous_history = registry.history.clone();
    // Local commands do not change `messages`, so the existing rich transcript
    // stays aligned. Appending to it directly avoids `reconcile_rich_history`
    // replacing a command-only transcript with the empty text track.
    let mut history = previous_history.clone();
    history.push(RichMessage::meta_user(LOCAL_COMMAND_CAVEAT));
    history.push(RichMessage::user(input_message));
    if let Some(output_message) = &output_message {
        history.push(RichMessage::user(output_message));
    }

    if let Err(error) = state.update_with_provider(
        messages,
        &history,
        None,
        registry.last_usage.clone(),
        registry.prompt_usage,
    ) {
        registry.history = previous_history;
        return Err(error);
    }
    registry.history = history;

    // Record command to enhanced history database
    if let Some(cmd_history) = &registry.command_history {
        let session_id = state.session.as_ref().map(|s| s.id.clone());
        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| p.to_str().map(String::from));
        let output_preview = output.map(|s| s.chars().take(500).collect());

        // Record with basic metadata - no timing/exit code for local commands
        let _ = cmd_history.record(
            command.to_string(),
            None, // duration_ms
            None, // exit_code (local commands don't have exit codes)
            output_preview,
            cwd,
            session_id,
        );
    }

    Ok(())
}

/// The `shouldQuery: false` half of legacy's `!` input
/// (`processBashCommand.tsx:126-138`): append the caveat, the
/// `<bash-input>` breadcrumb and the `<bash-stdout>/<bash-stderr>` result,
/// persist the turn and return without starting a provider request.
///
/// `stdout` is deliberately not escaped: legacy trusts the mapped content
/// (which may be its own `<persisted-output>` XML) and only escapes the
/// fallback, while `stderr` always goes through `escapeXml` (`:137`).
fn run_bash_mode_prompt(
    command: &str,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    registry: &mut ToolRegistry,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    let input_message = format!("<bash-input>{command}</bash-input>");
    let result = registry.local.run_bash_mode(command, cancelled);
    let output_message = format!(
        "<bash-stdout>{}</bash-stdout><bash-stderr>{}</bash-stderr>",
        result.stdout,
        escape_xml(&result.stderr)
    );
    let base = messages.len();
    messages.push(Message::user(LOCAL_COMMAND_CAVEAT));
    messages.push(Message::user(&input_message));
    messages.push(Message::user(&output_message));
    tty::record_transcript(tty::TranscriptEntry::user(input_message.clone()));
    tty::record_transcript(tty::TranscriptEntry::user(output_message.clone()));
    let previous_history = registry.history.clone();
    let mut history = session::reconcile_rich_history(&messages[..base], &previous_history);
    for text in [
        LOCAL_COMMAND_CAVEAT.to_owned(),
        input_message,
        output_message,
    ] {
        history.push(RichMessage::user(text));
    }
    if let Err(error) = state.update_with_provider(
        messages,
        &history,
        None,
        registry.last_usage.clone(),
        registry.prompt_usage,
    ) {
        messages.truncate(base);
        registry.history = previous_history;
        return Err(error);
    }
    registry.history = history;
    Ok(())
}

struct HeadlessPromptApiError {
    session_id: String,
    started: std::time::Instant,
}

fn new_headless_prompt_api_error(
    options: &Options,
    state: &SessionState,
    enabled: bool,
) -> Option<HeadlessPromptApiError> {
    (enabled && options.print && options.output_format == OutputFormat::StreamJson).then(|| {
        HeadlessPromptApiError {
            session_id: state.runtime_id(),
            started: std::time::Instant::now(),
        }
    })
}

fn finish_headless_prompt_api_error(
    owner: &HeadlessPromptApiError,
    error: &anyhow::Error,
) -> Option<anyhow::Error> {
    let rendered = commands::HeadlessApiError::from_error(
        error,
        owner.session_id.clone(),
        owner.started.elapsed().as_millis() as u64,
    )?;
    use std::io::Write as _;
    let mut out = io::stdout().lock();
    if let Err(output) = out
        .write_all(&rendered.stream_json())
        .and_then(|()| out.flush())
    {
        return Some(anyhow::anyhow!(
            "{error:#}; headless api-error frames write failed: {output:#}"
        ));
    }
    Some(commands::HeadlessApiErrorEmitted.into())
}

fn ask(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    prompt: &str,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
) -> Result<()> {
    ask_with_cancel(
        client,
        messages,
        state,
        writer,
        registry,
        permissions,
        prompt,
        Some(shutdown),
        queue,
    )
}

fn ask_headless_prompt(
    options: &Options,
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    prompt: &str,
    shutdown: &lifecycle::ShutdownController,
    queue: &TurnQueue,
    enabled: bool,
) -> Result<()> {
    let owner = new_headless_prompt_api_error(options, state, enabled);
    ask_with_cancel_and_sdk_permission(
        client,
        messages,
        state,
        writer,
        registry,
        permissions,
        prompt,
        Some(shutdown),
        queue,
        None,
        owner.as_ref(),
        None,
    )
}

fn ask_with_cancel(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    prompt: &str,
    shutdown: Option<&lifecycle::ShutdownController>,
    queue: &TurnQueue,
) -> Result<()> {
    ask_with_cancel_and_sdk_permission(
        client,
        messages,
        state,
        writer,
        registry,
        permissions,
        prompt,
        shutdown,
        queue,
        None,
        None,
        None,
    )
}

/// The session's `$5` spend-dialog latch — legacy's `haveShownCostDialog`
/// (`REPL.tsx:1538`), the state that makes the effect fire once per session.
///
/// It has to outlive one call: every user turn in a session reaches the mount
/// through a fresh `ask_with_cancel_*` invocation, and `tty.rs:6400-6402`
/// requires the SAME gate on every call — a per-call latch would re-fire the
/// crossing on the next turn while the billing gate is closed.
fn cost_threshold_gate() -> &'static std::sync::Mutex<tty::CostThresholdGate> {
    static GATE: std::sync::LazyLock<std::sync::Mutex<tty::CostThresholdGate>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(tty::CostThresholdGate::new()));
    &GATE
}

/// One completed turn's `$5` spend check (`REPL.tsx:2235-2247`), with the
/// prompt and the acknowledgement behind the `request` seam so the decision is
/// unit-testable without a terminal.
///
/// `interactive` is the port of "this effect only exists in the REPL": a
/// headless `-p`, piped, stream-json or SDK run must neither paint a dialog on
/// its own stdout nor consume the crossing, because it can do nothing with the
/// answer (`tty.rs:6357-6362` is the same rule from the dialog's side).
///
/// Returns whether the acknowledgement was written.
fn post_turn_cost_dialog(
    gate: &mut tty::CostThresholdGate,
    total_cost_usd: f64,
    home: &std::path::Path,
    interactive: bool,
    request: impl FnOnce() -> Result<Option<tty::CostAck>>,
) -> Result<bool> {
    if !interactive {
        return Ok(false);
    }
    // Seeds the latch from the persisted acknowledgement, consumes the first
    // crossing and only then consults the console-billing gate — legacy's order
    // (`REPL.tsx:2239-2245`). A `Suppressed` crossing is consumed too, so the
    // next turn is quiet.
    if !tty::cost_threshold_after_turn(gate, total_cost_usd, home).shows() {
        return Ok(false);
    }
    // `Ok(None)` = nothing was painted (no interactive terminal, plain REPL, or
    // an stdin that cannot deliver keys). The crossing stays consumed and
    // nothing may be acknowledged.
    if request()?.is_none() {
        return Ok(false);
    }
    // Both of the dialog's exits acknowledge identically
    // (`tty.rs:6439-6442`), so the answer value is never branched on.
    tty::acknowledge_cost_threshold(home)?;
    Ok(true)
}

/// [`ask_with_cancel`] plus the `--sdk-url` socket the turn may use to answer a
/// would-ask permission (`src/cli/print.ts:801-806`). Every non-SDK caller
/// passes `None`, so its permission path is byte-identical.
#[allow(clippy::too_many_arguments)]
fn ask_with_cancel_and_sdk_permission(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    prompt: &str,
    shutdown: Option<&lifecycle::ShutdownController>,
    queue: &TurnQueue,
    sdk_permission: Option<&print_io::SharedSdkRemoteIo>,
    api_error_owner: Option<&HeadlessPromptApiError>,
    initial_command: Option<&command_queue::QueuedCommand>,
) -> Result<()> {
    if prompt.is_empty() && initial_command.is_none() {
        bail!(
            "Error: Input must be provided either through stdin or as a prompt argument when using --print"
        );
    }
    let cancel = shutdown
        .map(|controller| api::CancellationToken::from_shutdown(&controller.cancellation_token()))
        .unwrap_or_else(api::CancellationToken::new);
    // Busy-keyboard seam: register this prompt's provider token so the TUI busy
    // pump's Esc/Ctrl+C can abort the in-flight request - legacy
    // `src/hooks/useCancelRequest.ts:95-102` (`abortSignal.abort()`), which ends
    // the task and keeps the REPL rather than exiting the app. The stored clone
    // shares the `Arc<AtomicBool>` every transport worker polls, so this stops
    // reads at the next check boundary without a socket abort, and the guard
    // releases when this function returns so a registration cannot outlive the
    // turn.
    //
    // Scoped to a turn the busy keyboard actually owns. `run_tui` installs the
    // keyboard before it calls this handler and folds it afterwards, so
    // `busy_turn_active()` is true for exactly the busy period the pump runs for.
    // The interrupt slot has one consumer (the pump) and no lock ordering against
    // other writers, so the `-p`, piped, stream-json and headless-test routes that
    // reach here with no keyboard installed must leave it alone rather than become
    // a second writer. Registering unconditionally is what made busy_turn's
    // `assert!(!turn_is_live())` start-of-test assertions fail in a full-suite run
    // while passing alone: `main.rs`'s own turn-running test helper fills the same
    // process-global slot.
    let _turn_interrupt = if tty::busy_turn::busy_turn_active() {
        Some(tty::busy_turn::register_turn_interrupt(&cancel))
    } else {
        None
    };
    // Every prompt this function runs — the one it was called with and each one
    // drained from the queue at turn end — goes through the same body below:
    // UserPromptSubmit hook, rewind snapshot, transcript row, `Message::user`,
    // provider turn and per-turn session commit. That is legacy's
    // `print.ts:2379` (`await drainCommandQueue()` inside the run loop) and the
    // TUI's `useQueueProcessor` → `handlePromptSubmit` path: a queued prompt is
    // not a different kind of turn.
    let mut pending = std::collections::VecDeque::new();
    pending.push_back((
        prompt.to_owned(),
        initial_command.map(command_queue::is_queued_command_visible),
        initial_command.map_or_else(Vec::new, attachments::queued_prompt_image_blocks),
        initial_command.and_then(|command| command.is_meta),
        initial_command.is_none_or(command_queue::is_host_command),
    ));
    let mut first_prompt = true;
    while let Some((raw_prompt, queued_visible, prompt_images, prompt_is_meta, allow_bash)) =
        pending.pop_front()
    {
        let from_queue_drain = !std::mem::replace(&mut first_prompt, false);
        // Idle producers may have accumulated audit events since the previous
        // turn boundary. Move them to the sink before this turn starts so the
        // bounded queue stays drained even across long tool/model pauses.
        queue.flush_audit();
        let live_policy = registry.live_controls.as_ref().map(|control| {
            let mut policy = permissions.clone();
            policy.apply_mode(control.mode());
            policy
        });
        let permissions = live_policy.as_ref().unwrap_or(permissions);
        // A block-valued follow-up can extract to nothing; it contributes no
        // user turn, same as an empty prompt never reaching this path.
        if raw_prompt.is_empty() && prompt_images.is_empty() {
            continue;
        }
        if from_queue_drain && let Some(visible) = queued_visible {
            tty::start_queued_prompt(visible.then_some(raw_prompt.as_str()))?;
        }
        // `processUserInput.ts:516-529`: `!` input is shell mode, not a model
        // turn. Legacy executes it before the UserPromptSubmit hook and returns
        // `shouldQuery: false`; the message pair stays in the transcript for the
        // next real prompt. The sigil is stripped with `getValueFromInput`
        // semantics (`inputModes`: one leading `!`).
        if allow_bash && let Some(command) = bash_mode_command(&raw_prompt) {
            run_bash_mode_prompt(command, messages, state, registry, || {
                cancel.check().is_err()
            })?;
            continue;
        }
        registry.sync_model_hooks(client);
        let prompt = match run_lifecycle_hook(
            registry,
            HookEvent::UserPromptSubmit,
            serde_json::json!({"event":"UserPromptSubmit", "prompt":raw_prompt, "session_id":state.runtime_id()}),
            &cancel,
        )? {
            HookOutcome::Allow | HookOutcome::Diagnostic { .. } => raw_prompt,
            HookOutcome::Block { reason } => bail!("user prompt blocked by hook: {reason}"),
            HookOutcome::Modified { payload } => payload
                .get("prompt")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .context("user prompt hook modification requires a string prompt")?,
        };
        // Legacy rebuilds the default system prompt for every user turn
        // (`src/screens/REPL.tsx:2804`) and caches only its sections, clearing
        // that cache at the two points the worktree can change mid-session
        // (`EnterWorktreeTool.ts:99`, `ExitWorktreeTool.ts:143`). Re-rendering
        // the cwd/worktree slice here means a worktree entered or exited by the
        // previous turn's tools reaches this turn's prompt; when neither moved,
        // the re-render is skipped and the cached prefix stays byte-identical.
        //
        // The check runs for every turn, not only after a worktree tool: legacy
        // reads `getCwd()` and `getCurrentWorktreeSession()` on each turn
        // (`src/constants/prompts.ts:674-681`), and both are process state any
        // turn's tools can move.
        registry.refresh_turn_prompt();
        let mut rollback_len = messages.len();
        // Capture the pre-turn filesystem state before the user request can cause
        // any Write/Edit/NotebookEdit calls. The visible message count is stable
        // across restarts and lets `/rewind N` address the same snapshot without
        // requiring UUIDs on the Rust-native Message type.
        if let Some(history) = registry.file_history.as_mut() {
            let _ = history.snapshot(format!("message-count-{rollback_len}"));
        }
        // Transcript sink for the TUI's Ctrl+O screen. With no TUI attached this
        // only appends to a capped global sink that nothing reads, so stdout is
        // byte-identical for `-p` and piped runs; the interactive loop pulls it
        // once per pass. See `tty::record_transcript`.
        let prompt_entry = tty::TranscriptEntry::user(prompt.clone());
        if queued_visible == Some(false) {
            tty::record_transcript(prompt_entry);
        } else {
            tty::record_scrollback_entry(prompt_entry);
        }
        // Record the mode for the turn that starts at this message count before
        // appending the prompt, matching legacy's per-user-message
        // `permissionMode` (`src/utils/messages.ts:473-519`). `--rewind-to` and
        // the picker restore this value, which has to exist in the file a later
        // process reads.
        if let Some(session) = state.session.as_mut() {
            session.record_permission_mode(permissions.mode().as_str());
        }
        messages.push(Message::user(&prompt));
        let outcome = if registry.rich {
            ask_rich(
                client,
                messages,
                state,
                writer,
                registry,
                permissions,
                &cancel,
                queue,
                sdk_permission,
                api_error_owner,
                &mut rollback_len,
                &prompt_images,
                prompt_is_meta,
            )
        } else {
            (|| -> Result<()> {
                let mut history = if let Some(session) = &state.session {
                    session::replay_history_for_provider(
                        &messages[..messages.len() - 1],
                        &registry.history,
                        session.metadata.rich_provider,
                        client.api_format(),
                    )?
                } else {
                    session::reconcile_rich_history(
                        &messages[..messages.len() - 1],
                        &registry.history,
                    )
                };
                let mut user_message = RichMessage::user(prompt);
                user_message.is_meta = prompt_is_meta;
                user_message.content.extend_from_slice(&prompt_images);
                history.push(user_message);
                let mut options = RichOptions {
                    tools: Vec::new(),
                    tool_choice: None,
                    reasoning_effort: registry.effort.clone(),
                    thinking_mode: registry.thinking_mode.clone(),
                    thinking_budget_tokens: registry.thinking_budget_tokens,
                    task_budget: registry.task_budget,
                };
                if let Some(live) = &registry.live_controls {
                    live.effort
                        .record_usage(registry.last_usage.as_ref(), registry.prompt_usage);
                    live.effort
                        .begin_request(busy_effort_mirror(client, registry), &mut options);
                }
                let request_history = registry.request_history_with_tools(&history, &[]);
                let request_overhead_tokens =
                    estimate_request_history_tokens(&registry.request_history_with_tools(&[], &[]));
                tty::report_turn_event(tty::TurnEvent::ProviderRequestStarted);
                let turn = client.send_rich(&request_history, &options, &cancel)?;
                if let Some(usage) = &turn.usage {
                    tty::report_turn_event(tty::TurnEvent::Usage(usage.clone()));
                }
                let mut prompt_usage = tokens::PromptOutputUsage::default();
                prompt_usage.record(turn.usage.as_ref());
                registry.prompt_usage = prompt_usage;
                registry.last_usage = turn.usage.clone();
                registry.last_input_tokens = input_tokens_from_usage(turn.usage.as_ref());
                registry.last_request_overhead_tokens =
                    usage_has_input_tokens(turn.usage.as_ref()).then_some(request_overhead_tokens);
                if let Some(live) = &registry.live_controls {
                    live.effort
                        .record_usage(turn.usage.as_ref(), registry.prompt_usage);
                }
                writer.validate_completed_turn(&turn)?;
                let answer = turn.text();
                history.push(turn.assistant_message());
                messages.push(Message::assistant(answer.clone()));
                if let Err(error) = state.update_with_provider(
                    messages,
                    &history,
                    Some(client.api_format()),
                    registry.last_usage.clone(),
                    registry.prompt_usage,
                ) {
                    messages.pop();
                    return Err(error);
                }
                registry.history = history;
                tty::report_turn_event(tty::TurnEvent::TurnFinished);
                writer.write_answer(&answer)?;
                Ok(())
            })()
        };
        if outcome.is_err() {
            // Restore the in-memory history only when no session commit occurred.
            if let Some(session) = &state.session {
                *messages = session.messages.clone();
                registry.history = session.rich_history.clone();
            } else {
                messages.truncate(rollback_len);
            }
            // A cancelled turn still leaves legacy's interruption marker in the
            // conversation, so the next request's context shows the user stopped
            // it (`createUserInterruptionMessage`, src/utils/messages.ts:545-560,
            // pushed at src/query.ts:1047). The turn still returns its error;
            // only the transcript gains the row.
            if cancel.check().is_err() {
                messages.push(Message::user(bridge_init::INTERRUPT_MESSAGE));
                registry
                    .history
                    .push(RichMessage::user(bridge_init::INTERRUPT_MESSAGE));
                tty::record_transcript(tty::TranscriptEntry::user(
                    bridge_init::INTERRUPT_MESSAGE.to_owned(),
                ));
                if let Err(error) = state.update_with_provider(
                    messages,
                    &registry.history,
                    None,
                    registry.last_usage.clone(),
                    registry.prompt_usage,
                ) {
                    eprintln!("codeness: could not record the interrupted turn: {error}");
                }
            }
            if let Some(owner) = api_error_owner
                && let Err(error) = &outcome
                && let Some(emitted) = finish_headless_prompt_api_error(owner, error)
            {
                return Err(emitted);
            }
            return outcome;
        }
        if let Some(answer) = messages.last().filter(|m| m.role == "assistant") {
            // Record from the committed history rather than reconstructing it, so the
            // plain and rich paths share one call site and a rolled-back turn never
            // leaves an assistant row behind (the err branch above restores history).
            tty::record_scrollback_entry(tty::TranscriptEntry::assistant(answer.content.clone()));
        }
        // `src/query/stopHooks.ts:136-156` — the background bookkeeping block
        // runs once per completed user turn and is skipped for `--bare`
        // (`isBareMode()`; bootstrap exports the flag as `CLAUDE_CODE_SIMPLE`,
        // so the env read covers both spellings) and for subagents (this loop
        // IS the main thread). The legacy call is `void executeAutoDream(...)`
        // — fire-and-forget — and this wiring is too: the whole gate/lock/fork
        // pipeline runs synchronously per turn here because the driver needs
        // `&mut registry` (its scan clock) and the fork blocks on provider I/O
        // anyway; the practical difference is that a `-p` run cannot exit
        // mid-fork (legacy could, leaving the lock stamped), which is the
        // safer half of the contract. Divergences — no
        // `appendSystemMessage` completion line, no DreamTask registry — are
        // recorded in the lane notes.
        // `isBareMode()` reads the `--bare` flag, which bootstrap exports as
        // `CLAUDE_CODE_SIMPLE`, so the env check covers both spellings from
        // inside the turn loop (`main.rs:3090`, `:3290` use the same pair).
        if !config::env_truthy("CLAUDE_CODE_SIMPLE") {
            // `stopHooks.ts:141-153` — extraction runs before autoDream in the
            // legacy block, and both are fire-and-forget there. Here each runs
            // synchronously; see `maybe_run_extract_memories` for the drain
            // argument.
            maybe_run_extract_memories(registry, client);
            maybe_run_auto_dream(registry, client, state);
        }
        // `src/query/stopHooks.ts:166-169` — chicago MCP turn-end cleanup:
        // auto-unhide the apps `prepareForAction` hid, then release the
        // cross-session lock. Legacy wraps it in
        // `if (feature('CHICAGO_MCP') && !toolUseContext.agentId) { try { … }
        // catch { /* silent — dogfooding cleanup, not critical path */ } }`.
        // `ask_with_cancel` IS the main loop (`:9857`, `:10285` — `agent_id`
        // is `None` here by construction), so the `!agentId` arm is this
        // function's existence; the gate port (`gates.rs:237`) is `true`.
        // `computer_use::cleanup` is `cleanup.ts`, always safe to call: it
        // short-circuits on `isLockHeldLocally()` and never panics.
        if computer_use::gates::get_chicago_enabled() {
            // `CleanupContext.hidden_during_turn` is the `wrapper` app-state
            // slice's shared `hiddenDuringTurn` set (`wrapper.tsx:101-115`
            // producer). The slice is process-global (`SessionContext::
            // production`'s static), so read it back through a throwaway
            // production context — no new state is fabricated here.
            let cu = computer_use::wrapper::SessionContext::production(
                &computer_use::wrapper::process_esc_hotkey(),
                false,
            );
            let hidden = cu.hidden_during_turn();
            let mut ctx = computer_use::turn_cleanup_context(
                if hidden.is_empty() {
                    None
                } else {
                    Some(hidden)
                },
                Box::new(move || cu.clear_hidden_during_turn()),
            );
            computer_use::cleanup::cleanup_computer_use_after_turn(&mut ctx);
        }
        // `REPL.tsx:2235-2247` — the $5 spend dialog, the one place legacy
        // raises it from: once per completed turn, after the turn's own
        // bookkeeping (stopHooks, computer-use cleanup) and before the queue
        // drain. `busy_turn_active()` is the interactive-only guard: `run_tui`
        // installs the busy keyboard around the submit handler that runs this
        // turn (`tty.rs:558-565`), so it is true for exactly the REPL-hosted
        // turns. That is legacy's "the effect exists only in the REPL": a `-p`,
        // piped, stream-json or SDK run must not paint a dialog on its own
        // stdout, nor consume the crossing it can do nothing with
        // (`tty.rs:6357-6362`).
        let cost_dialog_host = tty::busy_turn::busy_turn_active();
        if cost_dialog_host && let Ok(paths) = config::SettingsPaths::resolve() {
            // One latch per session (`haveShownCostDialog`, `REPL.tsx:1538`):
            // every turn in a session reaches this block through a fresh call.
            let mut cost_gate = cost_threshold_gate()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Advisory, like the two blocks above: a failed paint or config
            // write must not turn an already completed turn into an error.
            if let Err(error) = post_turn_cost_dialog(
                &mut cost_gate,
                api::ProviderAccounting::total_cost_usd(),
                &paths.codeness_home,
                cost_dialog_host,
                tty::request_cost_threshold_ack,
            ) {
                eprintln!("codeness: could not show the $5 spend dialog: {error}");
            }
        }
        // Turn end. Legacy's print loop drains the whole queue here
        // (`src/cli/print.ts:2379`), priority `now` > `next` > `later`, batching
        // consecutive prompts into one follow-up ask (`:1935-1961`). Each batch
        // re-enters this loop, so follow-ups take the same user-message path as
        // the first prompt instead of being injected into the finished turn.
        // Slash and bash commands are left in the queue by `take_turn_end`; the
        // interactive host owns those (`src/utils/queueProcessor.ts:66-92`).
        while let Some(batch) = queue.take_next_turn_end() {
            let text = batch.command.value.extract_text();
            let images = attachments::queued_prompt_image_blocks(&batch.command);
            if !text.is_empty() || !images.is_empty() {
                pending.push_back((
                    text,
                    Some(command_queue::is_queued_command_visible(&batch.command)),
                    images,
                    batch.command.is_meta,
                    false,
                ));
                break;
            }
        }
        queue.flush_audit();
    }
    Ok(())
}

struct ToolRegistry {
    live_controls: Option<tty::LiveControls>,
    /// Memory files already surfaced by relevant-memory recall this
    /// session, and their total surfaced bytes (the recall session budget
    /// the prefetch gate checks). Paths, matching `SurfacedMemory.path`.
    surfaced_memories: HashSet<String>,
    surfaced_memory_bytes: usize,
    definitions: Vec<ToolDefinition>,
    /// Tools that `--tools` denied as preset members left unnamed
    /// (`permissionSetup.ts:902-909`). Kept so `tool_permissions` can put them
    /// in the deny list: legacy narrows by DENYING, so the same names must be
    /// unavailable even on the child/subagent path, which builds its own pool.
    base_tools_denied: HashSet<String>,
    deferred_tools: HashSet<String>,
    search_pool: Vec<tools::tool_search::SearchableTool>,
    search_enabled: bool,
    references: std::collections::HashMap<String, Vec<String>>,
    local: LocalTools,
    private_agent_files: Option<(String, tools::EphemeralAgentSession)>,
    mcp: Arc<std::sync::Mutex<mcp::McpRegistry>>,
    mcp_entries: Vec<mcp::McpServerEntry>,
    rich: bool,
    stream: bool,
    hooks: hooks::ProcessHooks,
    instruction_hooks: hooks::ProcessHooks,
    /// The merged hook set minus every plugin hook: the base
    /// [`Self::refresh_plugin_hooks`] rebuilds from after `/reload-plugins`.
    ///
    /// `ProcessHooks` only extends (`hooks.rs:2167-2180`), so the plugin
    /// contribution merged in [`Self::discover_with_chrome`] cannot be removed
    /// from [`Self::hooks`] afterwards — rebuilding from this base IS the
    /// removal legacy's `clearRegisteredPluginHooks` performs
    /// (`state.ts:1446-1461`).
    plugin_hook_base: hooks::ProcessHooks,
    /// Whether THIS session may execute a hook command, resolved once at
    /// registry open and updated when the trust dialog is answered. Held on the
    /// registry rather than in a global because the two hook executors take
    /// `&ToolRegistry` and legacy's predicate is per-session state
    /// (`bootstrap/state.ts:1321`), not per-process-config.
    trust_gate: TrustGate,
    /// The workspace-trust/non-interactive verdict for MCP `headersHelper`
    /// commands, resolved before the registry opens and carried so subagent
    /// connections and later reconnects inherit the same gate.
    headers_helper: mcp::HeadersHelperContext,
    emit_hooks: bool,
    /// Grant rules contributed by the skill invoked in this turn, if any.
    ///
    /// These are *added* to the session policy (legacy `alwaysAllowRules`); they
    /// never restrict which tools are advertised or callable.
    skill_grants: Option<Vec<String>>,
    /// Enhanced command history with database storage, fuzzy search, and statistics.
    /// Initialized once per session and shared across turns.
    command_history: Option<Arc<command_history::CommandHistory>>,
    /// Legacy's `readFileState` for this session: the cache that records what
    /// file bytes the model has already been shown.
    ///
    /// Lives here rather than being rebuilt per turn because it is written on
    /// both sides. The file tools record through `Workspace`, which is folded in
    /// by `FileStateCache::merge_read_snapshots`; attachment expansion adds the
    /// `@`-mentions it injects. Rebuilding it per turn — the shape the lane 45
    /// handoff sketched — discards the second kind of write, so
    /// `AlreadyReadFile` and `get_changed_files` never fire and the wiring is
    /// worthless while still compiling.
    read_file_state: attachments::FileStateCache,
    /// The passive-LSP diagnostic registry (`LspDiagnosticRegistry`) this session
    /// shares with every language server it starts.
    ///
    /// One `Arc` serves both halves of the pipeline, which is why it lives here
    /// rather than being rebuilt per call: the sink handed to
    /// [`tools::lsp_tool::LspServerPool::new`] must be the SAME registry the
    /// attachment producer drains, or diagnostics are written into one map and
    /// read from another. `None` when the run has no LSP servers at all (bare
    /// mode, no plugin configs, or executable extensions not approved), which
    /// is also the state in which legacy's `lsp_diagnostics` label contributes
    /// nothing.
    lsp_diagnostics: Option<tools::lsp_tool::DiagnosticSink>,
    /// The IDE `DiagnosticTrackingService` (`src/services/diagnosticTracking.ts`)
    /// for this session, when an IDE MCP client is connected.
    ///
    /// It owns the baseline that `beforeFileEdited` snapshots and the turn's
    /// `getNewDiagnostics` drain compares against, so it must live for the whole
    /// session. `None` is legacy's state before `initialize` and makes the
    /// `diagnostics` attachment contribute nothing.
    ide_diagnostics: Option<std::sync::Arc<std::sync::Mutex<ide::IdeDiagnosticSession>>>,
    /// The last `selection_changed` notification the IDE transport recorded
    /// (`useIdeSelection.ts`). Refreshed once per user turn by
    /// [`ToolRegistry::begin_ide_query`]; `None` until the IDE sends one.
    ide_selection: Option<ide::IdeSelection>,
    /// `getConnectedIdeName(mcpClients)` for the connected IDE. Suppresses the
    /// `selected_lines_in_ide` attachment when absent, as legacy's
    /// `if (!ideName) return []` does.
    ide_name: Option<String>,
    /// The [`commands::plugin_reload_generation`] value this registry last
    /// rebuilt its LSP pool for. One `/reload-plugins` bumps the global once, so
    /// comparing rebuilds the pool exactly once per reload, no matter how many
    /// actions the session handles afterwards.
    plugin_reload_generation: u64,
    /// The session's resolved plugin content directories
    /// (`plugins::active_plugin_dirs`, resolved once in `run()`), the same list
    /// the `Skill` tool resolves an invocation against. The per-turn
    /// `skill_listing` reads it so a plugin-declared skill is offered to the
    /// model at all: legacy's `getSkillToolCommands` → `getCommands(cwd)`
    /// already merges `loadPluginCommands()` (`src/commands.ts:569-589`).
    plugin_dirs: Vec<std::path::PathBuf>,
    /// Kept for plugin reload, which must not restore hooks or LSP servers that
    /// startup excluded.
    plugin_executables_allowed: bool,
    /// Durable pre-edit backups used by conversation rewind.
    file_history: Option<file_history::FileHistory>,
    /// Permission answers the human gave with "don't ask again", held for the
    /// rest of the session.
    ///
    /// Legacy applies a dialog's `PermissionUpdate[]` to
    /// `toolPermissionContext.alwaysAllowRules` with destination `session`
    /// (`usePermissionHandler.ts:113-127`, `filesystem.ts:1414-1473`): session
    /// memory, never persisted settings. It lives on the registry rather than on
    /// `Permissions` because `Permissions` is an immutable policy rebuilt per call
    /// (`turn_permissions`), while these must outlive one turn; the `Arc` lets the
    /// approver closure write it while the executor closure holds the registry.
    approvals: Arc<std::sync::Mutex<SessionApprovals>>,
    history: Vec<RichMessage>,
    schema: Option<String>,
    effort: Option<String>,
    thinking_mode: Option<String>,
    /// Resolved `thinkingConfig.type: 'enabled'` budget, if any.
    thinking_budget_tokens: Option<u64>,
    /// `--max-turns` ceiling. `None` matches legacy's unlimited default.
    max_turns: Option<usize>,
    /// `--max-budget-usd` ceiling (`src/main.tsx:982`). `None` = no cap, which is
    /// legacy's default (`maxBudgetUsd === undefined` short-circuits both the
    /// `QueryEngine.ts:972` spend check and the `budget_usd` attachment).
    ///
    /// Compared against `api::ProviderAccounting::total_cost_usd()` — legacy's
    /// `getTotalCost()` — with `>=`, the operator legacy actually uses.
    max_budget_usd: Option<f64>,
    /// `--task-budget` (`src/main.tsx:988`): threaded to `RichOptions.task_budget`,
    /// which `providers.rs` turns into `output_config.task_budget` plus the
    /// `task-budgets-2026-03-13` beta header.
    task_budget: Option<api::TaskBudget>,
    /// `--fallback-model` (`src/main.tsx:1012`): the model the turn loop
    /// switches to when the transport reports the counted third 529
    /// (`src/query.ts:894-946`). `None` is legacy's default — a third
    /// consecutive 529 surfaces the repeated-overload error instead.
    fallback_policy: Option<model_runtime::FallbackModelPolicy>,
    /// `--permission-prompt-tool` (`src/main.tsx:994`). `None`/`"stdio"`/`""`
    /// mean "no MCP prompt tool"; any other name is resolved on the first
    /// would-ask call (`print.ts:4294-4324`) by
    /// `tool_loop::dispatch_call_with_permission_prompt`.
    permission_prompt_tool: Option<String>,
    /// `--sdk-url` is in effect. The turn loop forces legacy's `'stdio'`
    /// permission-prompt strategy for it (`print.ts:801-806`): a would-ask call
    /// is answered by the SDK host over the shared socket
    /// (`tool_loop::dispatch_call_via_sdk_permission`). Only when that handle is
    /// absent does the call refuse with [`SDK_STDIO_PERMISSION_REFUSAL`].
    sdk_url: bool,
    /// `input_tokens`/`prompt_tokens` from the most recent provider turn. Used as
    /// the `preTokens` recorded on a compact boundary; `None` until one arrives.
    last_input_tokens: Option<u64>,
    /// The WHOLE usage object from the most recent provider turn — legacy's
    /// `message.message.usage` on the newest assistant record that carries one
    /// (`tokenCountFromLastAPIResponse`, `tokens.ts:55-66`).
    ///
    /// [`Self::last_input_tokens`] is the input half of this same object and is
    /// kept separately because the compaction boundary wants exactly that number.
    /// The `token_usage` attachment wants the SUM with the cache and output
    /// halves, which is why the whole object is retained rather than re-derived.
    last_usage: Option<serde_json::Value>,
    /// Estimated request-only prompt, catalog and schema tokens included in
    /// the request that produced `last_usage`.
    last_request_overhead_tokens: Option<i64>,
    prompt_usage: tokens::PromptOutputUsage,
    /// The saved cost state restored by `restoreCostStateForSession`
    /// (`src/cost-tracker.ts:130-138`). Legacy's restore writes the process
    /// accumulator, which this port cannot reach from `main.rs`; the spend cap
    /// still has to see the prior total or a resumed `--max-budget-usd` run
    /// would restart its budget from zero.
    restored_cost: Option<session::SessionCostState>,
    /// `settings.outputStyle` (`src/utils/settings/types.ts:673-676`) — the value
    /// [`attachments::get_output_style_attachment`] emits (`attachments.ts:1595-1610`).
    ///
    /// The RAW merged setting, deliberately, not the resolved
    /// [`output_styles::OutputStyle`] the system prompt carries: legacy's producer
    /// never calls `getOutputStyleConfig()`, it reads `getSettings_DEPRECATED()`
    /// and emits the string verbatim. The two disagree whenever a plugin forces a
    /// style — `output_styles::load` then returns the plugin's own style — and
    /// the difference is not cosmetic: `builtin_output_style_name` knows only the
    /// two built-ins, so announcing the forced name would render nothing where
    /// legacy renders the selected style's sentence.
    ///
    /// `None` is legacy's `settings?.outputStyle === undefined`. The producer
    /// folds absent and `""` to `"default"` and then emits nothing, so the two
    /// are equivalent downstream (`|| 'default'`).
    output_style_setting: Option<String>,
    /// The per-message aggregate tool-result budget
    /// (`enforceToolResultBudget`, `toolResultStorage.ts:769-904`).
    ///
    /// Legacy keeps one `ContentReplacementState` per conversation thread on
    /// `ToolUseContext`, provisioned once by the REPL (`REPL.tsx:1535-1537`)
    /// and carried across turns; this registry is that session-scoped home.
    /// `ask_rich` provisions it once, then applies it to every request copy so
    /// the stored transcript keeps the ORIGINAL tool results, exactly as
    /// legacy's `messagesForQuery` copy does. The GrowthBook halves are
    /// resolved once in `discover` from `cachedGrowthBookFeatures`; the tool
    /// results directory is resolved lazily because the process session id is
    /// bound after registry open.
    budget: tools::tool_result_budget::BudgetSession,
    /// `getLastEmittedDate()` (`bootstrap/state.ts:1658-1664`, the `STATE` field at
    /// `:205`), written back from [`attachments::TurnStateUpdates::last_emitted_date`]
    /// after each turn.
    ///
    /// `None` is legacy's initial `null` (`:401`), which `get_date_change_attachments`
    /// treats as "first turn — record and emit nothing" (`attachments.ts:1416-1418`).
    /// Holding it is what makes the producer a midnight detector rather than a
    /// per-turn no-op: without the write-back every turn looks like the first.
    last_emitted_date: Option<String>,
    /// The prompt-turn history the reminder producers scan — legacy's `messages`
    /// argument, which every counter in the family walks backwards
    /// (`get_todo_reminder_turn_counts`, `get_plan_mode_attachment_turn_count`,
    /// `get_verify_plan_reminder_turn_count`, …).
    ///
    /// **Why the provider history alone is not enough.** An attachment turn
    /// contributes text that is merged into the user message it belongs to, and
    /// most reminder producers render no blocks at all, so the tag is not
    /// recoverable from `Vec<RichMessage>`. [`attachments::PromptTurnHistory`]
    /// records the tags as they are emitted; [`Self::turn_messages`] splices them
    /// back onto the provider history at the right turn.
    ///
    /// Holding it matters beyond the reminders: `PromptTurnAttachment`'s own doc
    /// says an EMPTY history makes `reminder_type_for` answer `"full"` every turn
    /// AND defeats the plan-mode throttle, so the plan-mode producer re-sends its
    /// full text on every single turn — a live defect at master, not a missing
    /// feature.
    turn_history: attachments::PromptTurnHistory,
    /// The `interactive` input this registry's advertised tool table was built
    /// with (`definitions_for_session(swarms, !options.print)`).
    ///
    /// Stored rather than re-derived because `isTodoV2Enabled()` is one of the two
    /// axes that table is filtered on, and `ask_rich` has no `options` to read it
    /// from. Keeping the same input the table used is what stops the reminder env
    /// and the advertised set from disagreeing about which world this session is
    /// in — a disagreement that would let `get_task_reminder_attachments` run
    /// while `TaskUpdate` is not advertised, or the reverse.
    interactive: bool,
    /// Throttle state for live `tool_progress` frames, shared (via `Arc`) with
    /// the streaming executor's [`streaming_tool_executor::ProgressReporter`]s
    /// so a call's start frame and its in-flight ticks cannot double-emit
    /// inside one throttle window.
    progress: std::sync::Arc<std::sync::Mutex<tty::ToolProgressState>>,
    /// `mcp_progress` events drained from the MCP registry after one
    /// `tools/call`, waiting to be attached to that call's `Completion`.
    ///
    /// The transport records a server's `notifications/progress` frames while
    /// the call is in flight (`mcp::ProgressSink`), but this synchronous client
    /// can only hand them over once `McpRegistry::call` returns. Queued here
    /// and attached at completion so the executor yields them as
    /// `tool_progress` frames before the result, in arrival order.
    mcp_progress: Vec<streaming_tool_executor::ProgressMessage>,
    context: context::ConversationContext,
    default_prompt: Option<DefaultPrompt>,
    default_prompt_append: Option<String>,
    /// Chrome's startup append (`BASE_CHROME_PROMPT` for `--chrome`, the skill
    /// hint for auto-enable; `main.tsx:1555-1557`, `:1577-1578`). Legacy keeps
    /// it in a local `appendSystemPrompt`, so it is NOT part of
    /// `Options::append_system_prompt` (the resume check compares that field
    /// against the saved value); [`configure_session_prompt`] composes the two.
    startup_prompt_append: Option<String>,
    instructions_tracker: agents::InstructionsLoadTracker,
    /// Resolved lazy (Read-triggered) instruction settings for this session, or
    /// `None` when a suppression rule applies (bare run with no opted-in
    /// `--add-dir`, or `CLAUDE_CODE_DISABLE_CLAUDE_MDS`). The turn loop drains
    /// the workspace's queued Read targets through this once per tool batch.
    lazy_settings: Option<instruction_context::LazySettings>,
    /// The one in-flight tool-use-summary generation — legacy's
    /// `nextPendingToolUseSummary` slot threaded through the query-loop state
    /// (`src/query.ts:211,318,1469`). Written after a dispatched tool batch
    /// when `CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES` is on, and resolved at the
    /// start of the next provider round (`src/query.ts:1054-1060`). It shares
    /// the session's model-routing settings snapshot with the child runner.
    summary_state: tool_use_summary::SummaryTurnState,
    model_hooks: Option<Arc<ApiModelHookRunner>>,
    /// The auto-dream turn-end runner — legacy's closure-scoped state inside
    /// `initAutoDream` (`autoDream.ts:123`), i.e. the session scan clock. The
    /// gates read live settings per turn (the executor is rebuilt per turn the
    /// same way, from the live `ApiClient` snapshot), so only this clock moves
    /// between turns.
    auto_dream: auto_dream::AutoDreamRunner,
    /// Turn-end memory extraction state (`initExtractMemories`'s closure).
    extract_memories: extract_memories::ExtractMemories,
    /// `initSessionMemory()`'s registration plus the threshold state machine
    /// (`sessionMemory.ts` / `sessionMemoryUtils.ts` module globals). The hook
    /// itself runs from the post-sampling point inside [`ask_rich`].
    session_memory: session_memory::SessionMemoryRuntime,
}

/// Permission answers the human gave with "don't ask again", held for the rest
/// of the session.
///
/// Legacy applies a dialog's `PermissionUpdate[]` to
/// `toolPermissionContext.alwaysAllowRules` / mode with destination `session`
/// (`usePermissionHandler.ts:113-127`, `filesystem.ts:1414-1473`): session
/// memory, never persisted settings. Kept off `Permissions` because that is an
/// immutable policy rebuilt per call while these outlive one turn, and behind
/// `Arc<Mutex<..>>` because the approver closure writes it while the executor
/// closure is mutably borrowing the registry.
#[derive(Clone, Default)]
struct SessionApprovals {
    /// Rule strings in legacy's `Tool` / `Tool(subject)` form.
    grants: Vec<String>,
    /// Set by the `AllEdits` persist answer — legacy's `setMode acceptEdits`
    /// suggestion (`filesystem.ts:1448-1451`).
    mode: Option<permissions::PermissionMode>,
    updates: Vec<permission_updates::PermissionUpdate>,
}

/// Layer the durable session approvals over the turn's policy.
///
/// Mode first, then grants: `apply_mode` rebuilds the base read/write/process
/// decisions exactly like a CLI-level mode switch, and grants are additive on
/// top (`with_grants` never denies). Pure, so the fold is testable without a
/// terminal.
fn fold_session_grants(base: &Permissions, session: &SessionApprovals) -> Permissions {
    let mut folded = base.clone();
    if let Some(mode) = session.mode {
        folded.apply_mode(mode);
    }
    if !session.grants.is_empty() {
        folded = folded.with_grants(session.grants.iter().cloned());
    }
    for update in &session.updates {
        update.apply_to_policy(&mut folded);
    }
    folded
}

/// Record one "don't ask again" answer. The rule string is built with legacy's
/// own serializer (`config::permission_rule_to_string`,
/// `permissionRuleParser.ts:141-142`), including its paren escaping, so a path
/// with parentheses cannot forge a broader rule.
fn record_approval_persist(session: &mut SessionApprovals, persist: &tty::ApprovalPersist) {
    match persist {
        tty::ApprovalPersist::Tool { tool_name, subject } => {
            // Shell tools NEVER record a content-free whole-tool grant here.
            // Legacy never offers one either: `Bash`'s session option always
            // carries a prefix rule (`Bash(npm run:*)`,
            // `shellRuleMatching.ts:221`, surfaced as the editable-prefix option
            // at `bashToolUseOptions.tsx:85-97`), and a bare `Bash` grant would
            // auto-allow every later command in the session. The tty option
            // builder currently still emits the bare form for a pathless tool
            // (`tty.rs default_approval_options`, `subject.is_none()` arm); this
            // lane records nothing for those tools — fail-closed toward legacy
            // while the option itself is owed a prefix-rule port (named in
            // `.loop/wave12-pending.md`). An accept still runs this call; only
            // the persistence is withheld.
            if subject.is_none() && matches!(tool_name.as_str(), "Bash" | "PowerShell") {
                return;
            }
            let rule = config::permission_rule_to_string(tool_name, subject.as_deref());
            if !session.grants.contains(&rule) {
                session.grants.push(rule);
            }
        }
        tty::ApprovalPersist::AllEdits => {
            session.mode = Some(permissions::PermissionMode::AcceptEdits);
        }
    }
}
























































































































































































































































































































































































/// `fileHistoryEnabled()` as a pure predicate, mirroring legacy `src/utils/fileHistory.ts:63-78`:
///
/// ```text
/// interactive = fileCheckpointingEnabled !== false && !DISABLE
/// non-interactive = ENABLE_SDK && !DISABLE
/// ```
///
/// Legacy reads `getGlobalConfig().fileCheckpointingEnabled` only on the
/// interactive arm; the SDK arm never consults it. The Rust port reads the
/// persisted global config through the same seam [`global_config_verbose`]
/// uses (`load_global_config` over `default_global_config()`, whose
/// `fileCheckpointingEnabled` default is `true`), so the interactive arm
/// defaults to enabled. The env-var reads use [`config::is_env_truthy`], the
/// port's `isEnvTruthy` (`envUtils.ts:32-37`: trim, lowercase, `'1'|'true'|'yes'|'on'`).
/// `non_interactive` is legacy's own term, computed by callers from
/// [`session_is_non_interactive`] (legacy `src/main.tsx:806-809`).
fn file_history_enabled(
    non_interactive: bool,
    file_checkpointing_enabled: bool,
    sdk_enabled: bool,
    disabled: bool,
) -> bool {
    if non_interactive {
        sdk_enabled && !disabled
    } else {
        file_checkpointing_enabled && !disabled
    }
}

/// [`file_history_enabled`] evaluated against this process's env and persisted
/// global config. The `(codeness_home, non_interactive)` form is the testable
/// seam; the zero-arg form resolves the home like [`global_config_verbose`] does.
fn file_history_enabled_for_home(codeness_home: &std::path::Path, non_interactive: bool) -> bool {
    let file = codeness_home.join("config.json");
    let backup = codeness_home.join("backups");
    let global =
        config::load_global_config(&file, &config::default_global_config(), &backup, 0).config;
    let file_checkpointing_enabled = global
        .get("fileCheckpointingEnabled")
        // Legacy's `!== false` check: only an explicit `false` disables. A
        // non-bool (e.g. a string) is not `false`, so it stays enabled — the
        // mirror of `global_config_verbose_in`, which answers true only for a
        // literal `true`.
        .map(|value| value != &serde_json::Value::Bool(false))
        // Missing key: `default_global_config()` carries `true`, so the merged
        // config already supplies the default; this fallback only fires if the
        // loader ever returns the key absent.
        .unwrap_or(true);
    file_history_enabled(
        non_interactive,
        file_checkpointing_enabled,
        config::env_truthy("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"),
        config::env_truthy("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING"),
    )
}

fn file_history_enabled_now(non_interactive: bool) -> bool {
    let Ok(paths) = config::SettingsPaths::resolve() else {
        // No resolvable home: mirror `global_config_verbose`, which answers
        // the default (here: the env-only arm? no — legacy's interactive arm
        // reads the merged default `true`). Keep the interactive default
        // enabled and let the env arms decide, exactly as the pure predicate
        // does with `file_checkpointing_enabled = true`.
        return file_history_enabled(
            non_interactive,
            true,
            config::env_truthy("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING"),
            config::env_truthy("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING"),
        );
    };
    file_history_enabled_for_home(&paths.codeness_home, non_interactive)
}

fn install_file_history(
    registry: &mut ToolRegistry,
    state: &SessionState,
    config_dir: &std::path::Path,
    non_interactive: bool,
) {
    install_file_history_gated(
        registry,
        file_history_enabled_now(non_interactive),
        state,
        config_dir,
    );
}

fn install_file_history_gated(
    registry: &mut ToolRegistry,
    enabled: bool,
    state: &SessionState,
    config_dir: &std::path::Path,
) {
    let cwd = std::env::current_dir().ok();
    registry.file_history =
        open_file_history(enabled, state.session.as_ref(), config_dir, cwd.as_deref());
}

/// Open the durable history for `session`, restoring a legacy transcript's
/// snapshots exactly once.
///
/// Legacy re-records every snapshot into the resumed session's JSONL and
/// copies the backups with `copyFileHistoryForResume`
/// (`src/utils/fileHistory.ts:922-1046`); Rust's manifest is that durable
/// record. `was_loaded` distinguishes the first open after an import from every
/// later resume, so a native session that still carries `migration_source`
/// never has its newly tracked state overwritten by the old transcript.
fn open_file_history(
    enabled: bool,
    session: Option<&Session>,
    config_dir: &std::path::Path,
    cwd: Option<&std::path::Path>,
) -> Option<file_history::FileHistory> {
    if !enabled {
        return None;
    }
    let session = session?;
    let cwd = cwd?;
    let mut history = file_history::FileHistory::open(config_dir, &session.id, cwd).ok()?;
    restore_legacy_file_history(&mut history, session);
    Some(history)
}

fn restore_legacy_file_history(history: &mut file_history::FileHistory, session: &Session) {
    if history.was_loaded() {
        return;
    }
    let Some(source) = session.metadata.migration_source.as_deref() else {
        return;
    };
    let log = match session_jsonl::read_transcript(std::path::Path::new(source)) {
        Ok(transcript) => file_history::legacy_file_history_from_transcript(&transcript),
        Err(_) => file_history::LegacyFileHistoryLog::default(),
    };
    // Legacy backups use `getClaudeConfigHomeDir()` (CLAUDE_CONFIG_DIR,
    // then ~/.codeness), with a separate backup format from native history.
    let legacy_config =
        crate::session::legacy_config_home().unwrap_or_else(|_| history.config_dir().to_path_buf());
    if let Err(error) = history.resume_legacy_log_from(&legacy_config, &log) {
        eprintln!("codeness: could not restore file history from {source}: {error}");
    }
}

fn shell_file_history_tool(name: &str) -> Option<tools::shell_mutations::ShellDialect> {
    match name {
        "Bash" => Some(tools::shell_mutations::ShellDialect::Bash),
        "PowerShell" => Some(tools::shell_mutations::ShellDialect::PowerShell),
        _ => None,
    }
}

impl ToolRegistry {
    /// Replace the MCP slice of `definitions` with the registry's live set.
    ///
    /// `McpRegistry::definitions` polls the pending auth completions and the
    /// `list_changed` sink (`rust/mcp.rs` `definitions`), while
    /// `self.definitions` is the startup snapshot. Legacy rebuilds
    /// `options.tools` from the live server state on every request
    /// (`useManageMCPConnections.ts:618-751` updates the server, `query.ts`
    /// re-advertises), so a `notifications/tools/list_changed` must reach the
    /// model without a restart. Built-in tools keep their first occurrence
    /// (legacy's advert-time `uniqBy(..., 'name')`).
    fn refresh_mcp_definitions(&mut self) {
        // Legacy's `client.onclose` starts the backoff loop for every
        // remote server whose transport dropped
        // (`useManageMCPConnections.ts:330-460`) and never awaits it: the
        // request path only records that a reconnect is wanted. The port
        // therefore claims each dropped server and runs its backoff on a
        // worker thread; nothing here connects or sleeps. Must be called
        // before `self.mcp` is locked, or the claim would self-lock.
        mcp::McpRegistry::spawn_closed_server_reconnects(
            &self.mcp,
            &self.mcp_entries,
            self.headers_helper,
            &mcp::McpReconnectPolicy::default(),
        );
        let (mcp_tools, family_tools) = {
            let mut mcp = self
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (mcp.definitions(), mcp.family_tool_definitions())
        };
        self.definitions.retain(|tool| {
            !mcp::is_mcp_tool_name(&tool.name)
                && tool.name != mcp::LIST_MCP_RESOURCES_TOOL_NAME
                && tool.name != mcp::READ_MCP_RESOURCE_TOOL_NAME
        });
        for tool in mcp_tools {
            if mcp::is_deferred_mcp_tool(&tool) {
                self.deferred_tools.insert(tool.name.clone());
            }
            if self.definitions.iter().any(|item| item.name == tool.name) {
                continue;
            }
            let description = tool.prompt_description();
            let mut definition = ToolDefinition::new(tool.name, description, tool.input_schema);
            if let Some(hint) = tool.search_hint.filter(|hint| !hint.trim().is_empty()) {
                definition = definition.with_search_hint(hint);
            }
            self.definitions.push(definition);
        }
        for tool in family_tools {
            if !self.definitions.iter().any(|item| item.name == tool.name) {
                self.definitions.push(tool);
            }
        }
    }

    fn close_mcp(&self) -> Result<()> {
        command_registry::set_mcp_prompt_source(None);
        self.mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .close()
    }

    fn prompt_input_for_request_tools(
        &self,
        request_tools: Option<&[ToolDefinition]>,
    ) -> Option<system_prompt::PromptInput> {
        self.default_prompt.as_ref().map(|prompt| {
            let mut input = prompt.input.clone();
            if let Some(request_tools) = request_tools {
                input.tools = request_tools.iter().map(|tool| tool.name.clone()).collect();
                input.deferred_tools = request_tools
                    .iter()
                    .filter(|tool| tool.defer_loading)
                    .map(|tool| tool.name.clone())
                    .collect();
                input.tool_search_enabled =
                    Some(request_tools.iter().any(|tool| tool.name == "ToolSearch"));
            }
            input
        })
    }

    fn default_system_text(&self) -> Option<String> {
        self.default_system_text_for_tools(None)
    }

    fn default_system_text_for_tools(
        &self,
        request_tools: Option<&[ToolDefinition]>,
    ) -> Option<String> {
        let input = self.prompt_input_for_request_tools(request_tools)?;
        let instructions = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_instructions();
        Some(system_prompt::wire_text(
            &system_prompt::sections(&input, &instructions),
            self.default_prompt_append.as_deref(),
        ))
    }

    /// The RICH-transport spelling of [`Self::default_system_text`].
    ///
    /// Legacy sends `[attribution-header, CLI prefix, ...sections]` where the
    /// prefix and the dynamic boundary are their own array ELEMENTS
    /// (`claude.ts:1364-1378`); the attribution header is still added by the
    /// adapter. Keeping the two separators in the joined text is what lets
    /// `api::expand_system_prompt_text` reconstruct the four blocks and the
    /// static block's `scope:'global'` marker. The non-rich path keeps
    /// `default_system_text` so the marker never reaches a plain-string system
    /// parameter.
    fn default_system_wire_text_for_tools(
        &self,
        request_tools: Option<&[ToolDefinition]>,
    ) -> Option<String> {
        let input = self.prompt_input_for_request_tools(request_tools)?;
        let instructions = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .all_instructions();
        let mut sections = system_prompt::sections(&input, &instructions);
        if input.compatible_provider {
            return Some(system_prompt::wire_text(
                &sections,
                self.default_prompt_append.as_deref(),
            ));
        }
        sections.insert(
            0,
            system_prompt::cli_sysprompt_prefix(
                input.interactive,
                self.default_prompt_append.is_some(),
            )
            .to_owned(),
        );
        Some(system_prompt::wire_text_with_boundary(
            &sections,
            self.default_prompt_append.as_deref(),
        ))
    }

    /// The individual prompt sections `analyzeContextUsage` counts
    /// (`src/utils/analyzeContext.ts:939`, `buildEffectiveSystemPrompt`).
    ///
    /// [`Self::default_system_text`] joins the same sections for the wire;
    /// legacy counts them one at a time so the [ANT-ONLY] table can name each
    /// one and the category total is their sum. The append prompt and
    /// `getSystemContext`'s gitStatus are separate entries in legacy's array
    /// too (`src/utils/systemPrompt.ts:118-120`, `analyzeContext.ts:283-293`).
    fn context_system_prompt_parts(
        &self,
        messages: &[Message],
    ) -> Vec<context_breakdown::SystemPromptPart> {
        let mut parts = Vec::new();
        if let Some(prompt) = self.default_prompt.as_ref() {
            let instructions = self
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .all_instructions();
            parts.extend(
                system_prompt::sections(&prompt.input, &instructions)
                    .into_iter()
                    .map(context_breakdown::SystemPromptPart::prompt),
            );
            if let Some(append) = self
                .default_prompt_append
                .as_deref()
                .filter(|text| !text.is_empty())
            {
                parts.push(context_breakdown::SystemPromptPart::prompt(append));
            }
        } else if let Some(system) = messages
            .iter()
            .find(|message| message.role == "system" && !message.content.is_empty())
        {
            // `--system-prompt` / a resumed custom prompt: legacy's
            // `customSystemPrompt` arm (`src/utils/systemPrompt.ts:112-120`).
            parts.push(context_breakdown::SystemPromptPart::prompt(
                system.content.as_str(),
            ));
        }
        // `getSystemContext()` (`src/context.ts:169-207`) is appended to the
        // system message by `ConversationContext::request_messages`, not part
        // of the section list. Probing with no messages yields exactly that
        // payload; the default prompt's own text is added by
        // `ToolRegistry::request_messages`, not by the context.
        if let Some(system) = self
            .context
            .request_messages(&[])
            .into_iter()
            .find(|message| message.role == "system" && !message.content.is_empty())
        {
            parts.push(context_breakdown::SystemPromptPart::context(
                "gitStatus",
                system.content,
            ));
        }
        parts
    }

    /// Re-render the worktree-dependent slice of the default prompt for the turn
    /// that is about to run.
    ///
    /// Legacy's equivalent is the `clearSystemPromptSections()` call inside
    /// `EnterWorktreeTool` (`:99`, "so env_info_simple recomputes with worktree
    /// context") and `ExitWorktreeTool` (`:143`), paired with the per-turn
    /// `getSystemPrompt` rebuild (`src/screens/REPL.tsx:2804`). The live flag is
    /// the tool-level record — legacy's `getCurrentWorktreeSession()`
    /// (`src/utils/worktree.ts:158`) — which both tools write and which startup
    /// seeds from the resumed transcript (`main.rs`'s `seeded_worktree`).
    ///
    /// Nothing else is rebuilt: the settings, memory, output-style and skill
    /// discovery behind the rest of the prompt stay the startup capture, so this
    /// cannot turn a turn into a re-capture.
    fn refresh_turn_prompt(&mut self) {
        let cwd = self.local.workspace().root().to_path_buf();
        let is_worktree = self.local.worktree_session().is_some();
        if let Some(prompt) = self.default_prompt.as_mut() {
            prompt.refresh_live_environment(&cwd, is_worktree);
        }
    }

    fn refresh_prompt_model(&mut self, client: &ApiClient) {
        let Some(prompt) = self.default_prompt.as_mut() else {
            return;
        };
        let provider = client.provider();
        let compatible = !provider.is_anthropic_messages();
        prompt.input.compatible_provider = compatible;
        prompt.input.global_cache = prompt_uses_global_cache(provider);
        let Some(env) = prompt.environment.as_mut() else {
            return; // A bare prompt only carries the client identity and cwd/date.
        };
        let model = client.model();
        if env.model_id != model || env.model.compatible_provider != compatible {
            env.model_id = model;
            env.model.compatible_provider = compatible;
            prompt.input.environment = prompt_environment::compute_simple_env_info(env);
        }
    }

    fn request_messages_with_tools(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Vec<Message> {
        let mut request = messages.to_vec();
        if let Some(text) = self.default_system_text_for_tools(Some(tools)) {
            request.insert(0, Message::system(text));
        }
        self.context.request_messages(&request)
    }

    fn request_history_with_tools(
        &self,
        messages: &[RichMessage],
        tools: &[ToolDefinition],
    ) -> Vec<RichMessage> {
        // Local command rows belong to the saved transcript. Filtering the
        // request copy here also covers resumed sessions and context estimates,
        // without dropping those rows from registry/session history on a save.
        let mut request = session::provider_history_without_local_commands(messages);
        if let Some(text) = self.default_system_wire_text_for_tools(Some(tools)) {
            request.insert(
                0,
                RichMessage {
                    role: "system".into(),
                    content: vec![api::ContentBlock::Text(text)],
                    is_meta: None,
                },
            );
        }
        self.context.request_history(request)
    }
    /// Layer the current skill's grants onto `permissions`.
    ///
    fn live_call_policy(&self, base: &Permissions, session: &SessionApprovals) -> Permissions {
        let mut policy = fold_session_grants(&self.turn_permissions(base), session);
        policy = policy.with_working_directories(
            self.local
                .workspace()
                .allowed_roots()
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        );
        if let Some(control) = &self.live_controls {
            let mode = control.mode();
            if policy.mode() != mode || policy.plan_mode() != mode.is_plan() {
                policy.apply_mode(mode);
            }
        }
        policy
    }

    fn apply_host_permission_updates(&mut self, updates: &[serde_json::Value]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let updates = updates
            .iter()
            .map(permission_updates::PermissionUpdate::parse)
            .collect::<Result<Vec<_>>>()?;
        let paths = config::SettingsPaths::resolve_with_settings(
            commands::settings_override_argument().as_deref(),
        )?;
        let enabled = config::enabled_setting_sources();
        let managed = config::local_policy_sources(&paths);
        let merged = config::load_settings_with_errors(&paths, &enabled, &managed, None).settings;
        let disable_bypass = merged["permissions"]["disableBypassPermissionsMode"].as_str()
            == Some("disable")
            || tty::bypass_remote_environment();
        self.apply_host_permission_updates_with_paths(updates, &paths, disable_bypass)
    }

    fn apply_host_permission_updates_with_paths(
        &mut self,
        updates: Vec<permission_updates::PermissionUpdate>,
        paths: &config::SettingsPaths,
        disable_bypass: bool,
    ) -> Result<()> {
        let mut directory_updates = Vec::new();
        let cwd = self.local.workspace().root();
        for update in &updates {
            anyhow::ensure!(
                update.mode() != Some(permissions::PermissionMode::BypassPermissions)
                    || !disable_bypass,
                "permission update cannot enable bypass when disabled by policy or the session environment"
            );
            if let Some((add, directories)) = update.directories() {
                for directory in directories {
                    let path = std::path::Path::new(directory);
                    let path = if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        cwd.join(path)
                    };
                    directory_updates.push((add, path));
                }
            }
        }
        let additional = if directory_updates.is_empty() {
            None
        } else {
            Some(
                self.local
                    .workspace()
                    .prepare_additional_root_updates(&directory_updates)?,
            )
        };
        for update in &updates {
            // A failed settings write must not silently become a session-only grant.
            update.persist(paths)?;
        }
        if let Some(additional) = additional {
            self.local
                .workspace_mut()
                .replace_additional_roots(additional);
        }
        for update in updates {
            if let Some(mode) = update.mode()
                && let Some(control) = &self.live_controls
            {
                if mode == permissions::PermissionMode::BypassPermissions {
                    control.set_bypass(true)?;
                } else {
                    control.set_host_mode(mode);
                }
            }
            self.approvals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .updates
                .push(update);
        }
        Ok(())
    }

    /// Legacy unions a skill's `allowed-tools` into
    /// `toolPermissionContext.alwaysAllowRules.command`, so the grant applies on
    /// top of the session policy instead of replacing it.
    fn turn_permissions(&self, permissions: &Permissions) -> Permissions {
        match self.skill_grants.as_ref() {
            Some(grants) => permissions.with_grants(grants.clone()),
            None => permissions.clone(),
        }
    }

    /// Union a skill's grants into the turn's active grant set.
    ///
    /// Mirrors the legacy dedup-union in `SkillTool.ts:794-800`: when one skill
    /// invokes another, the earlier skill's grants survive the later one.
    fn merge_skill_grants(&mut self, grants: &[String]) {
        let active = self.skill_grants.get_or_insert_with(Vec::new);
        for rule in grants {
            if !active.contains(rule) {
                active.push(rule.clone());
            }
        }
    }

    /// Rebuild the LSP pool from the plugin set as it exists on disk now.
    ///
    /// Legacy `reinitializeLspServerManager()` (`src/services/lsp/manager.ts:226-262`,
    /// called from `refreshActivePlugins`, `src/utils/plugins/refresh.ts:145`):
    /// best-effort shutdown of the old manager, then a fresh `initialize()` over
    /// the re-read configs. Before this, the pool was built once in
    /// [`ToolRegistry::open`] and `/reload-plugins` only recounted components, so
    /// a plugin that gained or lost LSP servers stayed at its startup shape for
    /// the life of the session.
    ///
    /// The advertising gate is the startup one, unchanged: executable
    /// extensions approved, not bare, not `CLAUDE_CODE_SIMPLE`,
    /// `ENABLE_LSP_TOOL` truthy, and a pool with at least one non-error server
    /// (`rust/main.rs:6776-6814`).
    fn reload_plugin_lsp(
        &mut self,
        plugin_dirs: &[std::path::PathBuf],
        paths: &config::SettingsPaths,
        bare: bool,
    ) -> Result<()> {
        if !self.plugin_executables_allowed {
            return Ok(());
        }
        let plugins_dir = paths.codeness_home.join("plugins");
        let configs = plugins::lsp_server_configs_for_advertising(
            plugin_dirs,
            &paths.codeness_home,
            &plugins_dir,
        );
        // The sink and the pool are one pair: servers write into the registry
        // the attachment producer drains. A reload that finds configs where
        // startup found none allocates it here, exactly as `open` does.
        if self.lsp_diagnostics.is_none() && !configs.is_empty() {
            self.lsp_diagnostics = Some(Arc::new(std::sync::Mutex::new(
                lsp_diagnostics::LspDiagnosticRegistry::new(),
            )));
        }
        let sink = self.lsp_diagnostics.clone();
        // Same workspace root the startup pool got (`main.rs:6739`):
        // `current_dir`, not `Workspace::root()`. The latter is canonicalized
        // with a `\\?\` prefix on Windows, which `path_to_file_url` would turn
        // into a bogus `file://?/...` URI for `textDocument/didOpen`.
        let root = std::env::current_dir()?;
        let (pool, _dropped) = tools::lsp_tool::LspServerPool::new(&configs, &root, sink);
        // Proper `shutdown`/`exit` rather than relying on `LspClient::drop`,
        // which kills the child without the protocol goodbye. Legacy treats this
        // shutdown as fire-and-forget (`manager.ts:250-256`), so the handshake is
        // bounded and a failure is reported without failing the slash command.
        if let Err(error) = self
            .local
            .shutdown_lsp_pool(tools::lsp_tool::DEFAULT_SHUTDOWN_DEADLINE)
        {
            eprintln!("codeness: LSP server shutdown during plugin reload failed: {error:#}");
        }
        self.local.set_lsp_pool(pool);
        self.definitions
            .retain(|definition| definition.name != tools::lsp_tool::LSP_TOOL_NAME);
        self.deferred_tools.remove(tools::lsp_tool::LSP_TOOL_NAME);
        let enabled = !bare
            && !tools::lsp_tool::bare_mode_from_env()
            && tools::lsp_tool::enabled_from_env()
            && self.local.is_lsp_connected();
        if enabled {
            let definition = tools::lsp_tool::definition();
            if definition.defer_loading {
                self.deferred_tools.insert(definition.name.clone());
            }
            if !self
                .definitions
                .iter()
                .any(|item| item.name == definition.name)
            {
                self.definitions.push(definition);
            }
        }
        Ok(())
    }

    /// Run [`Self::reload_plugin_lsp`] once for each `/reload-plugins`.
    ///
    /// Returns `true` when this call consumed a reload, so the caller can also
    /// refresh the subagent template, which otherwise keeps the old pool `Arc`.
    /// Re-merge the LIVE plugin hook set after a `/reload-plugins`.
    ///
    /// `/reload-plugins` swaps the process-wide plugin half
    /// (`commands.rs:17531`, legacy's `clearRegisteredPluginHooks` +
    /// re-register pair, `loadPluginHooks.ts:138-148`), but the set a turn
    /// reads was merged once in [`Self::discover_with_chrome`]
    /// (`main.rs:10402`), so an uninstalled or edited plugin's hooks kept
    /// firing for the life of the session.
    ///
    /// Legacy clears only what plugins registered (`state.ts:1446-1461`), so
    /// this replays the startup merge over [`Self::plugin_hook_base`] and then
    /// re-attaches the model transports bound after startup model selection.
    fn refresh_plugin_hooks(&mut self) {
        let prompt_runner = self.hooks.prompt_hook_runner();
        let agent_runner = self.hooks.agent_hook_runner();
        let session_id = self.hooks.session_id().map(str::to_owned);
        let execution_policy = self.hooks.execution_policy();
        let mut rebuilt = self.plugin_hook_base.clone();
        if self.plugin_executables_allowed {
            let mut plugin_hooks = commands::plugin_hooks();
            plugin_hooks.map_commands(|_, command| {
                command.trust_scope = hooks::HookTrustScope::Extension;
            });
            rebuilt.extend(&plugin_hooks);
        }
        rebuilt.set_execution_policy(execution_policy);
        if let Some(runner) = prompt_runner {
            rebuilt.set_prompt_hook_runner(runner);
        }
        if let Some(runner) = agent_runner {
            rebuilt.set_agent_hook_runner(runner);
        }
        if let Some(id) = session_id {
            rebuilt.set_session_id(id);
        }
        if let Some(cwd) = self.hooks.session_cwd().map(std::path::Path::to_path_buf) {
            rebuilt.set_session_cwd(cwd);
        }
        self.hooks = rebuilt;
        // Subagent turns run hooks through this snapshot (`main.rs:2273`), not
        // through the merged set, so it has to follow the swap or a removed
        // plugin's subagent hooks keep firing.
        self.local
            .set_agent_hooks(std::sync::Arc::new(self.hooks.clone()));
    }

    /// Whether a `/reload-plugins` this registry has not acted on yet is
    /// pending. See [`refresh_after_plugin_reload`].
    fn plugin_reload_pending(&self) -> bool {
        commands::plugin_reload_generation() != self.plugin_reload_generation
    }

    fn refresh_lsp_after_plugin_reload(
        &mut self,
        settings_path: Option<&str>,
        plugin_dirs: &[std::path::PathBuf],
        bare: bool,
    ) -> bool {
        let generation = commands::plugin_reload_generation();
        if generation == self.plugin_reload_generation {
            return false;
        }
        self.plugin_reload_generation = generation;
        // Legacy `initializeLspServerManager` returns before creating a manager
        // under `--bare`/`CLAUDE_CODE_SIMPLE` (`manager.ts:148-150`), so
        // `reinitializeLspServerManager` early-returns on 'not-started'
        // (`manager.ts:226-231`). Consume the generation without building a
        // pool the session is not allowed to use.
        if bare || tools::lsp_tool::bare_mode_from_env() {
            return false;
        }
        let paths = match config::SettingsPaths::resolve_with_settings(settings_path) {
            Ok(paths) => paths,
            Err(error) => {
                eprintln!("codeness: LSP pool reload skipped: {error:#}");
                return false;
            }
        };
        if let Err(error) = self.reload_plugin_lsp(plugin_dirs, &paths, bare) {
            eprintln!("codeness: LSP pool reload failed: {error:#}");
        }
        true
    }

    fn open(
        options: &Options,
        shutdown: &lifecycle::ShutdownController,
        plugin_dirs: &[std::path::PathBuf],
        headers_helper: mcp::HeadersHelperContext,
        chrome_entry: Option<mcp::McpServerEntry>,
    ) -> Result<Self> {
        Self::open_with_policy(
            options,
            shutdown,
            plugin_dirs,
            headers_helper,
            chrome_entry,
            headless_policy::AutomationMode::Compatible,
            headless_policy::PolicyOutcome::Approved,
            true,
        )
    }

    fn open_with_policy(
        options: &Options,
        shutdown: &lifecycle::ShutdownController,
        plugin_dirs: &[std::path::PathBuf],
        headers_helper: mcp::HeadersHelperContext,
        chrome_entry: Option<mcp::McpServerEntry>,
        automation_mode: headless_policy::AutomationMode,
        executable_extensions: headless_policy::PolicyOutcome,
        allow_local_mcp: bool,
    ) -> Result<Self> {
        // Session globals the advertised tool text depends on. Legacy resolves
        // the question preview format once at startup (`src/main.tsx:841-849`)
        // and interpolates `getMainLoopModel()` into the Bash commit trailer
        // (`src/utils/attribution.ts:73`); the tool table is built before any
        // turn exists, so the parsed session state is stamped here before the
        // definitions are assembled.
        tools::set_session_preview_format(tools::PreviewFormat::for_session());
        tools::set_session_model(options.model.clone());
        let definitions =
            tools::definitions_for_session(tools::swarms_enabled_from_env(), !options.print);
        let hooks = options
            .hooks_config
            .as_deref()
            .map(hooks::load_process_hooks)
            .transpose()?
            .unwrap_or_default();
        let cancelled = Arc::new(AtomicBool::new(false));
        let watcher_flag = Arc::clone(&cancelled);
        let shutdown_token = shutdown.cancellation_token();
        let watcher_done = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&watcher_done);
        let watcher = thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                if shutdown_token.is_cancelled() {
                    watcher_flag.store(true, Ordering::Release);
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let result = Self::discover_with_chrome(
            options,
            definitions,
            hooks,
            &cancelled,
            plugin_dirs,
            headers_helper,
            chrome_entry,
            automation_mode,
            executable_extensions,
            allow_local_mcp,
        );
        watcher_done.store(true, Ordering::Release);
        let _ = watcher.join();
        result
    }

    




















     

    fn discover_with_chrome(
        options: &Options,
        mut definitions: Vec<ToolDefinition>,
        mut hooks: hooks::ProcessHooks,
        cancelled: &AtomicBool,
        plugin_dirs: &[std::path::PathBuf],
        headers_helper: mcp::HeadersHelperContext,
        chrome_entry: Option<mcp::McpServerEntry>,
        automation_mode: headless_policy::AutomationMode,
        executable_extensions: headless_policy::PolicyOutcome,
        allow_local_mcp: bool,
    ) -> Result<Self> {
        let plugin_executables_allowed = executable_extensions.is_approved();
        let mut mcp = mcp::McpRegistry::new();
        // `--mcp-tool-prefix` (default `auto`): set before any server registers
        // so the first `rebuild_tools` already uses the chosen collision rule,
        // including the one-time stderr banner naming each qualified tool.
        mcp.set_tool_prefix(options.mcp_tool_prefix);
        // Legacy forwards an MCP server's `notifications/progress` frames to the
        // tool loop on every call, so its SDK stamps `_meta.progressToken` on
        // `tools/call` whenever a caller listens (`client.ts:3095-3110`,
        // `shared/protocol.js:638-652`). Here the listener is the
        // `tool_progress` frame channel, which only exists for a stream-json
        // session: `execute_with_progress` drains this sink into frames, and a
        // json/text run would drop them (and cannot emit one). So the token is
        // requested exactly when a consumer can render it, and every other
        // format keeps R10's token-free wire.
        //
        // Enabled once, here: it covers every server registered below and every
        // later reconnect, because `register` re-installs the flag.
        if options.output_format == OutputFormat::StreamJson {
            mcp.set_progress_enabled(true);
        }
        let mut mcp_entries = Vec::new();
        // Read the enterprise policy and the disabled lists ONCE for both connect
        // paths below; `startup_mcp_gates` is a settings-chain load plus one
        // project-config read, and the plugin loop would otherwise pay it per
        // plugin.
        let gates = mcp::startup_mcp_gates(options.settings.as_deref());
        // Legacy `main.tsx:1590-1601`: an enterprise `managed-mcp.json` has
        // exclusive control, so a dynamic `--mcp-config` is refused outright
        // unless every server in it is the internal `sdk`/`claude-vscode` one.
        //
        // The RAW document is checked rather than the parsed entries because the
        // loads below `bail!` on the unsupported `sdk` transport — a post-parse
        // check could never see the shape this exemption exists for and would
        // silently kill the VSCode case. `mcp_config_item_document` applies
        // legacy's inline-JSON-or-path rule here too (`main.tsx:1430-1457`), so
        // the exemption fires for both forms; reading the value as a path only
        // (the previous code) meant the JSON form always failed this check with
        // `Err(_) => false` and was refused even when it was the exact
        // `sdk`/`claude-vscode` document legacy allows. Inert on a host with no
        // admin file (`enterprise_locked` is false).
        if gates.enterprise_locked {
            for item in &options.mcp_config {
                let allowed = mcp::mcp_config_item_document(item)
                    .ok()
                    .as_ref()
                    .is_some_and(mcp::dynamic_mcp_document_allowed_with_enterprise);
                if !allowed {
                    bail!(
                        "You cannot dynamically configure MCP servers when an enterprise MCP config is present"
                    );
                }
            }
        }
        // `--mcp-config` is the one path that does NOT go through
        // getClaudeCodeMcpConfigs, so it must be policy-filtered here or the flag
        // defeats the enterprise allowlist (legacy closes the same hole at
        // `main.tsx:1511-1527`, whose comment names the bypass). Policy only:
        // `filterMcpServersByPolicy` never consults disabled-by-name, and gating
        // that here would diverge from legacy.
        //
        // Both value forms legacy accepts are handled by the loader: inline JSON
        // (`` --mcp-config '{"mcpServers":{…}}' ``) and a path. Legacy's help text
        // and its parser both document "JSON files or strings"
        // (`main.tsx:994`, `:1430-1457`); before this the inline form reached
        // `load_server_configs` as a filename and the run died with
        // `could not read MCP config {mcpServers:…} (os error 123)`.
        let manual_configs = match mcp::load_mcp_config_items(&options.mcp_config) {
            Ok(entries) => entries,
            Err(error) => {
                if automation_mode == headless_policy::AutomationMode::Strict {
                    let decision = headless_policy::evaluate_mcp_server(
                        headless_policy::McpServerInput {
                            source: headless_policy::McpSource::CommandLine,
                            approval: headless_policy::McpApproval::Approved,
                            configuration: headless_policy::McpConfiguration::Invalid,
                            policy: headless_policy::McpPolicy::Allowed,
                        },
                    );
                    eprintln!(
                        "codeness: strict automation: {}: command-line MCP configuration",
                        decision.outcome.as_str()
                    );
                }
                return Err(error);
            }
        };
        let mut allowed_manual = Vec::new();
        let mut blocked_manual = Vec::new();
        for entry in manual_configs {
            let policy = if mcp::is_mcp_server_allowed_by_policy(
                entry.name(),
                Some(&entry),
                &gates.policy,
            ) {
                headless_policy::McpPolicy::Allowed
            } else {
                headless_policy::McpPolicy::Denied
            };
            let decision = headless_policy::evaluate_mcp_server(headless_policy::McpServerInput {
                source: headless_policy::McpSource::CommandLine,
                approval: headless_policy::McpApproval::Approved,
                configuration: headless_policy::McpConfiguration::Valid,
                policy,
            });
            match decision.outcome {
                headless_policy::PolicyOutcome::Approved => allowed_manual.push(entry),
                headless_policy::PolicyOutcome::PolicyDenied => {
                    if automation_mode == headless_policy::AutomationMode::Strict {
                        eprintln!(
                            "codeness: strict automation: {}: command-line MCP server {}",
                            decision.outcome.as_str(),
                            entry.name()
                        );
                    }
                    blocked_manual.push(entry.name().to_owned());
                }
                headless_policy::PolicyOutcome::ApprovalRequired
                | headless_policy::PolicyOutcome::ConfigurationError => {
                    unreachable!("validated command-line MCP entries are approved")
                }
            }
        }
        mcp::report_policy_blocked(&blocked_manual);
        for entry in allowed_manual {
            if cancelled.load(Ordering::Acquire) {
                bail!("MCP discovery cancelled");
            }
            mcp_entries.push(entry.clone());
            let server_name = entry.name().to_owned();
            let discovered = match mcp.register_cancelable(
                server_name.clone(),
                entry.connect(headers_helper)?,
                cancelled,
            ) {
                Ok(discovered) => discovered,
                Err(error) if mcp::error_kind(&error) == Some(mcp::McpErrorKind::Auth) => {
                    mcp.note_auth_required_from_entry(&entry);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for tool in discovered {
                if definitions.iter().any(|item| item.name == tool.name) {
                    bail!(
                        "MCP public tool name {} conflicts with an existing tool",
                        tool.name
                    );
                }
                // Legacy hands the model `prompt()`, which truncates
                // `description()` to 2048 chars (`client.ts:1784-1789`,
                // `:214-218`). Reading `tool.description` directly advertised the
                // raw value; an OpenAPI-generated server can put tens of KB there.
                let description = tool.prompt_description();
                let mut definition = ToolDefinition::new(tool.name, description, tool.input_schema);
                if let Some(hint) = tool.search_hint.filter(|hint| !hint.trim().is_empty()) {
                    definition = definition.with_search_hint(hint);
                }
                definitions.push(definition);
            }
        }
        // The Chrome entry (`main.tsx:1550-1553`) is merged into
        // `dynamicMcpConfig` AFTER the `--mcp-config` policy filter, so legacy
        // never applies `filterMcpServersByPolicy` to it; it is added here, past
        // that filter, to keep the same exemption. The enterprise exclusivity
        // check (`:1590-1601`) runs AFTER the merge and therefore DOES reject
        // it, so a managed-mcp.json deployment refuses `--chrome` exactly like a
        // non-`sdk` `--mcp-config` entry.
        //
        // The connection is fail-open. Legacy's MCP client records a failed
        // server and keeps the session; this build's `--claude-in-chrome-mcp` is
        // still a dispatch stub (`main.rs` `DispatchTarget::ChromeMcp`), so a
        // hard failure here would make every `--chrome` session die at startup
        // while the r135/r136 native-host install is perfectly usable. The
        // entry is still recorded so `/mcp` sees it, and the failure is logged
        // under the integration's own prefix.
        if let Some(entry) = chrome_entry {
            if gates.enterprise_locked {
                bail!(
                    "You cannot dynamically configure MCP servers when an enterprise MCP config is present"
                );
            }
            mcp_entries.push(entry.clone());
            let server_name = entry.name().to_owned();
            let connected = entry
                .connect(headers_helper)
                .and_then(|client| mcp.register_cancelable(server_name.clone(), client, cancelled));
            match connected {
                Ok(discovered) => {
                    for tool in discovered {
                        if definitions.iter().any(|item| item.name == tool.name) {
                            bail!(
                                "MCP public tool name {} conflicts with an existing tool",
                                tool.name
                            );
                        }
                        let description = tool.prompt_description();
                        let mut definition =
                            ToolDefinition::new(tool.name, description, tool.input_schema);
                        if let Some(hint) = tool.search_hint.filter(|hint| !hint.trim().is_empty())
                        {
                            definition = definition.with_search_hint(hint);
                        }
                        definitions.push(definition);
                    }
                }
                Err(error) => log_debug(&format!(
                    "[Claude in Chrome] MCP server {server_name} unavailable: {error}"
                )),
            }
        }
        // Project `.mcp.json` servers, filtered to the ones the user approved.
        // Legacy loads them from the ancestor walk and then drops every server
        // whose status is not `approved` (`src/services/mcp/config.ts:1164-1170`);
        // user-scope and `--mcp-config` servers are not gated (`:1181-1187`).
        //
        // `--strict-mcp-config` short-circuits this whole auto-discovery to an
        // empty set (`main.tsx:1815`, `strictMcpConfig ? {servers:{}} :
        // getClaudeCodeMcpConfigs(...)`). The explicit `--mcp-config` servers
        // still connect because they were spread onto `mcp_entries`/`definitions`
        // by the loop above, exactly as legacy spreads `dynamicMcpConfig` past
        // the short-circuit. So the gate lives here, at the discovery call, not
        // inside `connect_startup_servers` (which knows nothing of the flag).
        //
        // The IDE entry is the one exception the strict short-circuit does
        // not suppress: legacy's `--strict-mcp-config` gate only replaces
        // `getClaudeCodeMcpConfigs(...)` with `{servers:{}}` (`main.tsx:1815`);
        // `dynamicMcpConfig` is spread AFTER that call in the same expression
        // and is written by `useIDEIntegration`'s `setDynamicMcpConfig`
        // (`useIDEIntegration.tsx:37-52`), which no strict flag gates. So
        // the IDE injection runs unconditionally, both inside and outside the
        // `!options.strict_mcp_config` guard below.
        if automation_mode == headless_policy::AutomationMode::Strict {
            let cwd = std::env::current_dir()?;
            let approval = mcp::startup_project_mcp_approval(options.settings.as_deref());
            for file in mcp::project_mcp_config_files(&cwd) {
                if !file.is_file() {
                    continue;
                }
                let Ok(entries) = mcp::load_server_configs(&file) else {
                    let decision = headless_policy::evaluate_mcp_server(
                        headless_policy::McpServerInput {
                            source: headless_policy::McpSource::Project,
                            approval: headless_policy::McpApproval::Pending,
                            configuration: headless_policy::McpConfiguration::Invalid,
                            policy: headless_policy::McpPolicy::Allowed,
                        },
                    );
                    eprintln!(
                        "codeness: strict automation: {}: project MCP config {}",
                        decision.outcome.as_str(),
                        file.display()
                    );
                    continue;
                };
                for entry in entries {
                    let approved = approval.is_approved(entry.name());
                    let allowed = mcp::is_mcp_server_allowed_by_policy(
                        entry.name(),
                        Some(&entry),
                        &gates.policy,
                    );
                    let decision = headless_policy::evaluate_mcp_server(
                        headless_policy::McpServerInput {
                            source: headless_policy::McpSource::Project,
                            approval: if approved {
                                headless_policy::McpApproval::Approved
                            } else {
                                headless_policy::McpApproval::Pending
                            },
                            configuration: headless_policy::McpConfiguration::Valid,
                            policy: if allowed {
                                headless_policy::McpPolicy::Allowed
                            } else {
                                headless_policy::McpPolicy::Denied
                            },
                        },
                    );
                    if !decision.outcome.is_approved() {
                        eprintln!(
                            "codeness: strict automation: {}: project MCP server {}",
                            decision.outcome.as_str(),
                            entry.name()
                        );
                    }
                }
            }
        }
        let ide_entry = ide_startup_entry(options.ide);
        if !options.strict_mcp_config {
            mcp::connect_startup_servers_with_ide_and_local(
                &mut mcp,
                &mut mcp_entries,
                &mut definitions,
                cancelled,
                options.settings.as_deref(),
                ide_entry,
                headers_helper,
                allow_local_mcp,
            )?;
        } else if !ide_entry.is_empty() {
            mcp::connect_startup_servers_with_ide_and_local(
                &mut mcp,
                &mut mcp_entries,
                &mut definitions,
                cancelled,
                options.settings.as_deref(),
                ide_entry,
                headers_helper,
                allow_local_mcp,
            )?;
        }
        // The non-plugin half of this session's hook set, kept so a
        // `/reload-plugins` can rebuild the merged set from it:
        // `ProcessHooks` only extends (`hooks.rs:2167-2180`), so the previous
        // plugin half cannot be peeled off `hooks` once merged.
        let non_plugin_hooks = hooks.clone();
        if !plugin_dirs.is_empty() {
            for path in plugin_dirs {
                if !path.is_dir() {
                    bail!("plugin directory does not exist: {}", path.display());
                }
            }
            // ONE load pass rather than a discovery call plus a per-plugin
            // `load_plugin_hooks` loop: `plugins::load_plugin_pass` is
            // `loadAllPlugins` step 3 (`cachePluginSettings`,
            // `pluginLoader.ts:3203-3204`) followed by `loadPluginHooks`
            // (`loadPluginHooks.ts:91-148`), the same pair the `/reload-plugins`
            // handler drives through `reload_plugin_pass`
            // (`commands.rs:17591`). The pass PUBLISHES the plugin settings
            // base as a side effect, and that is the point of calling it here:
            // with the per-plugin loop the base stayed `None`, so every later
            // settings read merged the plugin layer and threw it away.
            let pass = plugins::load_plugin_pass(plugin_dirs)?;
            let report = pass.report;
            if let Some(error) = report.diagnostics.first() {
                bail!(
                    "plugin discovery {}: {}",
                    error.path.display(),
                    error.message
                );
            }
            // Merge every legacy event, not just the six the main loop
            // emits: SubagentStop/SessionEnd/PreCompact/... would otherwise
            // Preserve extension provenance for direct hook runners as well as
            // the startup gate that omits unapproved executable extensions.
            let mut plugin_hooks = pass.hooks;
            plugin_hooks.map_commands(|_, command| {
                command.trust_scope = hooks::HookTrustScope::Extension;
            });
            if plugin_executables_allowed {
                hooks.extend(&plugin_hooks);
            }
            for plugin in &report.plugins {
                plugins::validate_prompt_activation(plugin)?;
                // Enterprise-exclusive config drops plugin servers
                // (`config.ts:1084-1096`); `strictPluginOnlyCustomization` does
                // NOT -- it keeps them and drops user/project instead
                // (`:1098-1099`, `pluginOnlyPolicy.ts:10-13`). The two flags
                // have opposite polarity on this source, which is why
                // `mcp_source_allowed` is asked here rather than one merged
                // `admin_locked` bool: collapsing them would silently erase every
                // plugin from a plugin-only-locked deployment and nothing else
                // would complain. Workspace trust is an independent gate: an
                // unapproved plugin contributes no MCP entries to connect or
                // reconnect, regardless of their later `dynamic` scope stamp.
                if !plugin_executables_allowed
                    || !mcp::mcp_source_allowed(mcp::McpSourceKind::Plugin, &gates)
                {
                    continue;
                }
                for mut entry in plugins::load_plugin_mcp_servers(plugin)? {
                    if cancelled.load(Ordering::Acquire) {
                        bail!("MCP discovery cancelled");
                    }
                    // Legacy plugin servers are stamped `scope: 'dynamic'`
                    // (`mcpPluginIntegration.ts:346-356`), which is outside the
                    // project/local helper gate.
                    entry.set_scope(mcp::McpScope::Dynamic);
                    if !mcp::is_mcp_server_allowed_by_policy(
                        entry.name(),
                        Some(&entry),
                        &gates.policy,
                    ) {
                        mcp::report_policy_blocked(&[entry.name().to_owned()]);
                        continue;
                    }
                    mcp_entries.push(entry.clone());
                    let server_name = entry.name().to_owned();
                    let discovered = match mcp.register_cancelable(
                        server_name.clone(),
                        entry.connect(headers_helper)?,
                        cancelled,
                    ) {
                        Ok(discovered) => discovered,
                        Err(error) if mcp::error_kind(&error) == Some(mcp::McpErrorKind::Auth) => {
                            // Keep the full entry: the plugin server's `McpAuth`
                            // call starts the OAuth flow from it
                            // (`mcp.rs:9955`, `:10268`). Info-only records left
                            // the flow unavailable (`mcpfollow.md` §6.2).
                            mcp.note_auth_required_from_entry(&entry);
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    for tool in discovered {
                        if definitions.iter().any(|item| item.name == tool.name) {
                            bail!(
                                "MCP public tool name {} conflicts with an existing tool",
                                tool.name
                            );
                        }
                        // Same cap as the startup sources above: `--mcp-config`
                        // servers must not advertise a longer description than
                        // the same server found at startup would.
                        let description = tool.prompt_description();
                        let mut definition =
                            ToolDefinition::new(tool.name, description, tool.input_schema);
                        if let Some(hint) = tool.search_hint.filter(|hint| !hint.trim().is_empty())
                        {
                            definition = definition.with_search_hint(hint);
                        }
                        definitions.push(definition);
                    }
                }
            }
        }
        // Family tools (ListMcpResources/ReadMcpResource) join the advertised
        // pool once a registered server advertises resources -- legacy's
        // one-shot `resourceToolsAdded` latch (client.ts:2229-2357).
        for definition in mcp.family_tool_definitions() {
            if !definitions.iter().any(|item| item.name == definition.name) {
                definitions.push(definition);
            }
        }
        let mut deferred_tools: HashSet<String> = mcp
            .definitions()
            .iter()
            .filter(|tool| mcp::is_deferred_mcp_tool(tool))
            .map(|tool| tool.name.clone())
            .collect();
        deferred_tools.extend(
            definitions
                .iter()
                .filter(|tool| mcp::family_tool_should_defer(&tool.name))
                .map(|tool| tool.name.clone()),
        );
        let cwd = std::env::current_dir()?;
        // Legacy reads `skipWebFetchPreflight` from the merged settings
        // snapshot inside the tool call (`src/tools/WebFetchTool/utils.ts:386`);
        // this session resolves the same chain once and hands the verdict to
        // the production `WebFetcher` construction. Absent keeps legacy's
        // default: the domain preflight runs.
        let web_settings = {
            let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
            let enabled = config::enabled_setting_sources();
            let policy = config::local_policy_sources(&paths);
            // `plugins::plugin_settings_base()` is the lowest-priority layer the
            // cascade starts from — the base `load_plugin_pass` above published
            // (`plugins.rs:7999`). Passing `None` here merged a plugin's
            // `settings.agent` and then discarded it.
            let merged = config::load_settings_with_errors(
                &paths,
                &enabled,
                &policy,
                plugins::plugin_settings_base().as_ref(),
            );
            tools::WebSettings::from_environment(merged.skip_web_fetch_preflight())
        };
        let mut local =
            LocalTools::new_with_web_settings(&cwd, &options.add_dir, None, web_settings)?;
        // AskUserQuestion's answer source. Legacy's tool is only answerable
        // through its permission dialog (`AskUserQuestionPermissionRequest.tsx`),
        // so the responder exists exactly where that dialog would: an
        // interactive session (`session_is_non_interactive` is legacy's own
        // `print || !stdout.isTTY` rule). A `-p`/piped run installs none and
        // `ask_user::execute` keeps bailing "requires an interactive answer
        // source", which is the honest headless result rather than an invented
        // empty answer.
        //
        // The preview format is resolved for every session, interactive or not:
        // it gates HTML preview validation (`AskUserQuestionTool.tsx:158-181`)
        // and the advertised prompt arm (`prompt()`, `:117-125`), both of which
        // legacy evaluates regardless of interactivity.
        local.set_preview_format(tools::PreviewFormat::for_session());
        if !session_is_non_interactive(options, io::stdout().is_terminal()) {
            local.set_question_responder(tty::question_dialog::responder());
        }
        // The one registry every language server writes into and the attachment
        // producer drains. `None` until a server config exists, so a run with no
        // LSP never allocates it and the `lsp_diagnostics` label stays empty for
        // the same reason legacy's does.
        let mut lsp_diagnostics: Option<tools::lsp_tool::DiagnosticSink> = None;
        if plugin_executables_allowed
            && !options.bare
            && !tools::lsp_tool::bare_mode_from_env()
            && !plugin_dirs.is_empty()
        {
            if let Ok(paths) =
                config::SettingsPaths::resolve_with_settings(options.settings.as_deref())
            {
                let plugins_dir = paths.codeness_home.join("plugins");
                let lsp_configs = plugins::lsp_server_configs_for_advertising(
                    plugin_dirs,
                    &paths.codeness_home,
                    &plugins_dir,
                );
                if !lsp_configs.is_empty() {
                    // Handing the pool the real sink is the whole of half 1:
                    // without it `LspClient::accept_diagnostics`
                    // (`lsp_tool.rs:1081-1083`) hits its `let Some(sink) = … else
                    // { return; }` early return on EVERY pushed diagnostic, so the
                    // registry stayed empty no matter what a server reported.
                    let sink: tools::lsp_tool::DiagnosticSink = Arc::new(std::sync::Mutex::new(
                        lsp_diagnostics::LspDiagnosticRegistry::new(),
                    ));
                    let (pool, _dropped) = tools::lsp_tool::LspServerPool::new(
                        &lsp_configs,
                        &cwd,
                        Some(Arc::clone(&sink)),
                    );
                    local.set_lsp_pool(pool);
                    lsp_diagnostics = Some(sink);
                    if tools::lsp_tool::enabled_from_env() && local.is_lsp_connected() {
                        let lsp_def = tools::lsp_tool::definition();
                        if lsp_def.defer_loading {
                            deferred_tools.insert(lsp_def.name.clone());
                        }
                        if !definitions.iter().any(|item| item.name == lsp_def.name) {
                            definitions.push(lsp_def);
                        }
                    }
                }
            }
        }
        // `src/tools.ts:29-35` / `:235`: `cronTools` is a
        // `feature('AGENT_TRIGGERS')` spread inside `getAllBaseTools()`, so the
        // Cron trio is advertised exactly when that gate holds. Measured, not
        // assumed: `.loop/24h-100/docs/REACHABILITY_VERDICT.md` §2 shows
        // `bun --feature=AGENT_TRIGGERS` moving the legacy oracle from 24 to 27
        // tools with `CronCreate`/`CronDelete`/`CronList` present, and the
        // GrowthBook arm (`tengu_kairos_cron`) defaults TRUE — so a legacy build
        // does serve them and their absence here was a real gap, not an exclusion.
        //
        // Appended here rather than inside
        // `tools::definitions_with_swarms_and_tool_search` because that
        // function's 28/29-entry contract is asserted in four places
        // (`tools/mod.rs` `definitions.len() == 28` and the `advertised_set`
        // tests), and legacy does not put the trio in a fixed table either — it
        // is a conditional spread. This is the same post-session append shape the
        // `LSP` push directly above uses.
        //
        // `cron::cron_enabled()` folds all three arms: the build flag
        // (`CODENESS_CRON_ENABLED`, standing in for `feature()`, which has no
        // `process.env` path in legacy — measured: `BUN_FEATURE_FLAG_*` does
        // nothing), `tengu_kairos_cron`'s documented default, and
        // `CLAUDE_CODE_DISABLE_CRON` as the live kill switch.
        if tools::cron::append_advertised(&mut definitions, tools::cron::cron_enabled()) {
            for name in [
                tools::cron::CRON_CREATE_TOOL_NAME,
                tools::cron::CRON_DELETE_TOOL_NAME,
                tools::cron::CRON_LIST_TOOL_NAME,
            ] {
                // `shouldDefer: true` on all three (`Cron*Tool.ts:39/41/60`).
                deferred_tools.insert(name.to_owned());
            }
        }
        // `isToolSearchEnabledOptimistic()` (`src/tools.ts:249`) is a RUNTIME
        // decision with two halves: the `getToolSearchMode()` cascade AND the
        // `ANTHROPIC_BASE_URL` proxy guard. It now runs inside
        // `tools::definitions_for_session` -> `tool_search_enabled_for_session`,
        // so the tool is already in `definitions` when the gate is on and absent
        // when it is off. Pushing it a second time here produced a duplicate
        // entry whenever both verdicts agreed (the previous condition consulted
        // only the mode, so a proxied base URL still advertised the tool that the
        // beta content type would then have been rejected for — gh-30912).
        // The request-time half still narrows it: `tool_discovery::request_tools`
        // drops `ToolSearch` when this session is not deferring tools.
        debug_assert!(
            definitions
                .iter()
                .filter(|item| item.name == tools::tool_search::TOOL_SEARCH_TOOL_NAME)
                .count()
                <= 1,
            "ToolSearch must be declared at most once"
        );
        // Legacy always hands the model the full tool set: `-p` goes through
        // runHeadlessStreaming with `tools: allTools`, and the interactive loop
        // does the same. The filters below only ever narrow that set, so an
        // invocation with no tool-related flags still gets every built-in tool.
        // (An earlier revision cleared the table here, which left a plain
        // `codeness -p "..."` with zero tools -- nothing like legacy.)
        let mut base_tools_denied: HashSet<String> = HashSet::new();
        if !options.tools.is_empty() {
            // Legacy does not allow-list with `--tools`; it DENIES the preset
            // members the base list omits (`permissionSetup.ts:902-909`), so
            // anything outside `getToolsForDefaultPreset()` survives being left
            // unnamed -- every MCP tool, and the `StructuredOutput`/`ToolSearch`
            // synthetics appended below. A plain `retain` deleted all of those,
            // which is why `--tools mcp__server__x` used to strip every built-in.
            let preset = permissions::default_preset_tool_names(
                tools::swarms_enabled_from_env(),
                !options.print,
                std::env::var(tools::ENABLE_TASKS_ENV).ok(),
            );
            base_tools_denied = permissions::tools_denied_by_base_tools(&options.tools, &preset);
            definitions.retain(|item| !base_tools_denied.contains(&item.name));
        }
        // Filter only after the pool is complete: this keeps the built-in Skill
        // name reserved against MCP collisions while ensuring the request and
        // system/init tool lists cannot expose its schema when disabled.
        tools::remove_skill_tool_when_slash_commands_disabled(
            &mut definitions,
            options.disable_slash_commands,
        );
        // Legacy orders the advertised set before adding the synthetic output
        // tool: `assembleToolPool` (src/tools.ts:345-366) and
        // `mergeAndFilterTools` (src/utils/toolPool.ts:55-79) keep built-ins as
        // a contiguous sorted prefix and append a separately sorted MCP
        // partition, so sorting must happen while `definitions` still holds
        // only real tools.
        sort_advertised_tools(&mut definitions);
        if let Some(raw) = &options.json_schema {
            // Legacy's startup install (`src/main.tsx:1892-1906`) treats an
            // unusable schema as telemetry, not a fatal error:
            // `createSyntheticOutputTool` returns an error object, the run logs
            // `tengu_structured_output_failure` and continues with the ordinary
            // tool pool (no `StructuredOutput` tool installed). This port used
            // to abort the whole process on `OutputSchema::parse`, which turned
            // a parseable-but-invalid `--json-schema` into an immediate exit
            // instead of a plain text run.
            if let Ok(schema) = output::OutputSchema::parse(raw) {
                if let Ok(definition) = schema.tool_definition() {
                    if definitions
                        .iter()
                        .any(|item| item.name == "StructuredOutput")
                    {
                        bail!("StructuredOutput conflicts with a registered tool");
                    }
                    definitions.push(definition);
                }
            }
        }
        // Settings hooks are a session-wide snapshot: merge every event into
        // the runner the runtime call sites already read. `hooks` at this
        // point holds `--hooks-config` plus plugin hooks, so appending it to
        // the settings snapshot keeps settings first (legacy's source order)
        // without dropping the explicit/plugin sources.
        let (mut instruction_hooks, include_nonmanaged) = session_settings_hooks(options)?;
        let nonmanaged_instructions: Vec<_> =
            hooks.commands_for(HookEvent::InstructionsLoaded).to_vec();
        let mut session_hooks = instruction_hooks.clone();
        session_hooks.extend(&hooks);
        hooks = session_hooks;
        // Everything except the plugin half, frozen for
        // `ToolRegistry::refresh_plugin_hooks`: a reload re-merges the LIVE
        // plugin set onto this base, so an uninstalled or edited plugin's hooks
        // stop firing instead of being layered over by the new ones
        // (`state.ts:1446-1461`, gh-29767).
        let mut plugin_hook_base = instruction_hooks.clone();
        plugin_hook_base.extend(&non_plugin_hooks);
        if include_nonmanaged {
            for command in nonmanaged_instructions {
                instruction_hooks.add_command(HookEvent::InstructionsLoaded, command);
            }
        }
        let mcp = Arc::new(std::sync::Mutex::new(mcp));
        command_registry::set_mcp_prompt_source(Some(Arc::new(mcp::RegistryPromptSource::shared(
            Arc::clone(&mcp),
        ))));
        // `getSettings_DEPRECATED()?.outputStyle`, read ONCE here for the same
        // reason legacy reads it from a session-cached settings object: the value
        // feeds the `output_style` attachment on every turn, and re-loading the
        // whole settings chain per turn would make a mid-session edit change the
        // model's instructions halfway through a conversation. Legacy's own
        // `/output-style` says so out loud ("Changes take effect on the next
        // session", `commands.rs:215`), and the setting it writes is this key.
        //
        // A settings load failure is not fatal: `discover` already tolerates
        // unusable settings elsewhere, and `None` here is legacy's `undefined`,
        // which the producer folds to "default" and then emits nothing for.
        let (output_style_setting, budget_enabled, budget_limit_override, session_memory, thinking) = {
            let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
            let enabled = config::enabled_setting_sources();
            let policy = config::local_policy_sources(&paths);
            let merged = config::load_settings_with_errors(
                &paths,
                &enabled,
                &policy,
                plugins::plugin_settings_base().as_ref(),
            )
            .settings;
            // GrowthBook halves for the per-message tool-result budget.
            // Legacy reads them with `getFeatureValue_CACHED_MAY_BE_STALE`
            // (`toolResultStorage.ts:418` for `tengu_hawthorn_window`, `:451`
            // for `tengu_hawthorn_steeple`); this build has no GrowthBook
            // client, so the merged settings' `cachedGrowthBookFeatures` is
            // the faithful source -- the same mechanism `maybe_run_auto_dream`
            // uses for `tengu_onyx_plover`. See `budget_gates_from_settings`
            // for the truthiness/type rules.
            let (budget_enabled, budget_limit_override) = budget_gates_from_settings(&merged);
            // `initSessionMemory()` (`src/services/SessionMemory/sessionMemory.ts:357`):
            // resolved ONCE here, at the same startup point legacy calls it
            // (`setup.ts:294`). The cached gate and `tengu_sm_config` are read
            // from the same `cachedGrowthBookFeatures` channel as the budget
            // gates; legacy re-reads the cached gate on every hook run, but a
            // process that never refreshes its cache answers the same value,
            // so holding it is the same decision without a disk read per turn.
            let features = merged.get("cachedGrowthBookFeatures");
            let session_memory = session_memory::SessionMemoryRuntime::new(
                session_memory::init_session_memory(
                    options.bare || config::env_truthy("CLAUDE_CODE_SIMPLE"),
                    config::env_truthy("CLAUDE_CODE_REMOTE"),
                    compact::is_auto_compact_enabled_for_process(),
                ),
                session_memory::gate_enabled(
                    features,
                    std::env::var(session_memory::SESSION_MEMORY_OPT_IN_ENV)
                        .ok()
                        .as_deref(),
                ),
                session_memory::remote_config(features),
            );
            (
                output_style_setting(&merged),
                budget_enabled,
                budget_limit_override,
                session_memory,
                session_thinking_with_settings(options, &merged),
            )
        };
        let (thinking_mode, thinking_budget_tokens) = thinking;
        // IDE consumer state. The startup loop connected the `ide` entry only
        // when the gate was open and detection found exactly one IDE; without a
        // client there is nothing to track, so both fields stay empty and the
        // producers contribute nothing (legacy's pre-`initialize` state).
        let ide_name = mcp_entries
            .iter()
            .find_map(|entry| entry.ide_name().map(str::to_owned));
        let ide_diagnostics = if mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .has_server("ide")
        {
            Some(std::sync::Arc::new(std::sync::Mutex::new(
                ide::IdeDiagnosticSession::new(std::sync::Arc::clone(&mcp), "ide", cfg!(windows)),
            )))
        } else {
            None
        };

        Ok(Self {
            definitions,
            base_tools_denied,
            deferred_tools,
            search_pool: Vec::new(),
            search_enabled: false,
            references: std::collections::HashMap::new(),
            local,
            mcp,
            mcp_entries,
            // The rich loop is what actually offers `definitions` to the model,
            // so it must run whenever tools are available -- otherwise a plain
            // `codeness -p "..."` would advertise no tools. Note `rich` and
            // `stream` are independent: with `stream == false` the rich loop
            // uses the non-streaming `send_rich`, so enabling this does not
            // force SSE on providers that answer with a single JSON body.
            rich: true,
            stream: options.output_format == OutputFormat::StreamJson,
            hooks,
            instruction_hooks,
            // Every registry — this one and the two test seams — starts at the
            // ANSWERED gate, so a hook cannot run in a session that never
            // resolved trust. `run()` replaces it with the real, possibly
            // pre-dialog, value at the position documented on
            // [`resolve_workspace_trust_at_startup`]; `TrustGate::default()` is
            // `Blocked` precisely so that a construction site which forgets to
            // set it fails closed instead of quietly executing a project hook.
            trust_gate: TrustGate::default(),
            headers_helper,
            emit_hooks: options.include_hook_events,
            skill_grants: None,
            read_file_state: attachments::FileStateCache::new(),
            lsp_diagnostics,
            ide_diagnostics,
            ide_selection: None,
            ide_name,
            plugin_hook_base,
            plugin_reload_generation: commands::plugin_reload_generation(),
            plugin_dirs: plugin_dirs.to_vec(),
            plugin_executables_allowed,
            file_history: None,
            command_history: None,
            private_agent_files: None,
            live_controls: None,
            surfaced_memories: HashSet::new(),
            surfaced_memory_bytes: 0,
            approvals: Arc::new(std::sync::Mutex::new(SessionApprovals::default())),
            history: Vec::new(),
            schema: options.json_schema.clone(),
            effort: options
                .effort
                .as_deref()
                .map(commands::normalize_effort)
                .transpose()?
                .flatten()
                .or_else(|| thinking_implied_effort(options).map(str::to_owned)),
            thinking_mode,
            thinking_budget_tokens,
            // Legacy has no default turn ceiling: `--max-turns` is optional and
            // only enforced when explicitly supplied (`if (maxTurns && ...)`).
            // `None` here means "loop until the model stops calling tools".
            max_turns: options.max_turns,
            max_budget_usd: options.max_budget_usd,
            task_budget: options.task_budget.map(|total| api::TaskBudget {
                total,
                remaining: None,
            }),
            fallback_policy: None,
            permission_prompt_tool: options.permission_prompt_tool.clone(),
            sdk_url: options.sdk_url_enabled(),
            last_input_tokens: None,
            last_usage: None,
            last_request_overhead_tokens: None,
            prompt_usage: Default::default(),
            restored_cost: None,
            output_style_setting,
            budget: tools::tool_result_budget::BudgetSession {
                enabled: budget_enabled,
                limit_override: budget_limit_override,
                tool_results_dir: None,
                state: None,
            },
            last_emitted_date: None,
            turn_history: attachments::PromptTurnHistory::new(),
            // The same `interactive` the advertised table above was built with
            // (`definitions_for_session(swarms, !options.print)`).
            interactive: !options.print,
            progress: std::sync::Arc::new(std::sync::Mutex::new(tty::ToolProgressState::default())),
            mcp_progress: Vec::new(),
            context: context::ConversationContext::default(),
            default_prompt: None,
            default_prompt_append: None,
            startup_prompt_append: None,
            instructions_tracker: agents::InstructionsLoadTracker::default(),
            // Resolve the lazy (Read-triggered) instruction settings once, at
            // registry construction. `options` is in scope here, and this is the
            // same `SettingsPaths::resolve_with_settings` the eager loader uses at
            // 2066/2184 (those are other functions, so paths is NOT in scope at
            // the turn loop — resolve once and store it on the registry).
            //
            // Canonicalize `cwd`: the eager workspace canonicalizes its root
            // (`Workspace::new` -> `root.canonicalize()`), and the lazy loader
            // gates each Read target against these roots. A short/8.3 path
            // (`C:\Users\ADMINI~1\...`) would fail that prefix check and silently
            // inject nothing — the author of the loader hit exactly this and it
            // cost a wrong test, so it is pinned here rather than discovered again.
            lazy_settings: {
                let mut paths =
                    config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
                if let Ok(canonical) = paths.cwd.canonicalize() {
                    paths.cwd = canonical;
                }
                instruction_context::LazySettings::resolve(&paths, &options.add_dir, options.bare)?
            },
            summary_state: tool_use_summary::SummaryTurnState::default(),
            model_hooks: None,
            auto_dream: auto_dream::AutoDreamRunner::default(),
            extract_memories: extract_memories::init_extract_memories(),
            session_memory,
        })
    }

    /// Rebuild the ToolSearch pool from the tools this request advertises.
    ///
    /// `permissions` is the same policy the turn loop passes to
    /// `tool_discovery::enabled`; a blanket-denied tool is not searchable. The
    /// projection comes from [`tools::searchable_tool`], which carries the
    /// legacy `searchHint` (`src/Tool.ts:378`). This host path used to build
    /// `SearchableTool` by hand and drop the hint, so a hint-only query such as
    /// "definitions" could not find `LSP` even though
    /// [`tools::LocalTools::execute_tool_search`] could.
    fn rebuild_search_pool(&mut self, permissions: &Permissions) {
        let pool: Vec<_> = self
            .definitions
            .iter()
            .filter(|tool| !permissions.is_blanket_denied(&tool.name))
            .map(|tool| tools::searchable_tool(tool, self.deferred_tools.contains(&tool.name)))
            .collect();
        self.search_pool = pool;
    }

    /// `closeOpenDiffs(ideClient)` at prompt submission
    /// (`src/screens/REPL.tsx:2699-2702`): every submitted prompt closes the
    /// IDE's diff tabs, with every error swallowed (`ide.ts:1270-1279`).
    fn close_ide_diffs(&mut self) {
        let mut registry = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !registry.has_server("ide") {
            return;
        }
        let client = ide::ide_client_view("ide");
        let mut rpc = ide::RegistryIdeRpc::new(&mut *registry, "ide");
        ide::close_open_diffs(&mut rpc, &client);
    }

    /// The IDE half of `REPL.tsx:2699`'s query start: adopt the newest
    /// `selection_changed` the MCP transport recorded, and reset the diagnostic
    /// tracker's baseline for the new query (`diagnosticTracking.ts:330-346`).
    fn begin_ide_query(&mut self) {
        let notifications = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take_selection_notifications("ide");
        if let Some(selection) = notifications
            .iter()
            .find_map(ide::selection_from_notification)
        {
            self.ide_selection = Some(selection);
        }
        if let Some(session) = &self.ide_diagnostics {
            session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .handle_query_start();
        }
    }

    /// The [`attachments::PromptTurnState`] a live turn hands
    /// [`attachments::inject_prompt_attachments_with_state`]: the budget pair plus
    /// the two inputs the diagnostic labels need.
    ///
    /// The diagnostic half is the reason this cannot stay a free function. Legacy
    /// gates both labels on `toolUseContext.options.tools.some(t =>
    /// toolMatchesName(t, BASH_TOOL_NAME))` (`attachments.ts:2855-2858`,
    /// `:2884-2888`) — the tools THIS REQUEST advertises, not the registered pool.
    ///
    /// `bash_tool_available` is read off `definitions`, which the turn loop has
    /// already filtered through the deferred-tool and `--tools` deny passes by the
    /// time it builds the request. That ordering is deliberate: a Bash the
    /// permission layer removed is not "available to act on" a diagnostic, which
    /// is exactly the question legacy's gate asks. A deferred Bash still counts —
    /// `toolMatchesName` reads the tool object, not whether it was promoted.
    ///
    /// Returns the sink OWNED (`Arc::clone`) rather than borrowed so the caller can
    /// hold it across the `&mut registry` destructuring below; the clone is one
    /// refcount bump and keeps the same registry.
    fn attachment_turn_state(
        &self,
        max_budget_usd: Option<f64>,
        used_cost_usd: f64,
    ) -> (
        attachments::PromptTurnState<'static>,
        Option<tools::lsp_tool::DiagnosticSink>,
    ) {
        let mut state = budget_attachment_state(max_budget_usd, used_cost_usd);
        state.bash_tool_available = self
            .definitions
            .iter()
            .any(|definition| definition.name == crate::agents::BASH_TOOL_NAME);
        (state, self.lsp_diagnostics.clone())
    }

    /// Drain the frames the last MCP call queued for the executor.
    fn take_mcp_progress(&mut self) -> Vec<streaming_tool_executor::ProgressMessage> {
        std::mem::take(&mut self.mcp_progress)
    }

    /// One `mcp_progress` lifecycle frame (`started` / `completed` / `failed`).
    fn mcp_lifecycle_message(
        call: &tools::ToolCall,
        server: &str,
        tool: &str,
        status: &str,
        elapsed_ms: Option<u64>,
        elapsed_seconds: f64,
    ) -> streaming_tool_executor::ProgressMessage {
        streaming_tool_executor::ProgressMessage {
            tool_use_id: call.id.clone(),
            tool_name: call.name.clone(),
            elapsed_seconds,
            mcp: Some(mcp::mcp_progress_lifecycle_data(
                server, tool, status, elapsed_ms,
            )),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn execute(&mut self, call: &tools::ToolCall, cancel: &api::CancellationToken) -> ToolResult {
        self.execute_with_progress(call, cancel, None)
    }

    /// [`Self::execute`] with the in-flight progress callback the streaming
    /// executor hands to a running shell call. Only the shell arm reports;
    /// every other arm behaves exactly as [`Self::execute`].
    fn execute_with_progress(
        &mut self,
        call: &tools::ToolCall,
        cancel: &api::CancellationToken,
        progress: Option<&mut dyn FnMut()>,
    ) -> ToolResult {
        if call.name == "ToolSearch" {
            if !self.search_enabled {
                return ToolResult::failure(&call.id, "ToolSearch is not enabled for this request");
            }
            let deferred: Vec<_> = self
                .search_pool
                .iter()
                .filter(|tool| tool.deferred)
                .collect();
            return match tools::tool_search::execute(&call.input, &self.search_pool, &deferred, &[])
            {
                Ok(raw) => {
                    let result: serde_json::Value = match serde_json::from_str(&raw) {
                        Ok(result) => result,
                        Err(error) => return ToolResult::failure(&call.id, error),
                    };
                    let names: Vec<String> = result["matches"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|name| name.as_str().map(str::to_owned))
                        .collect();
                    if names.is_empty() {
                        ToolResult::success(&call.id, "No matching deferred tools found")
                    } else {
                        self.references.insert(call.id.clone(), names.clone());
                        ToolResult::success(&call.id, serde_json::json!(names.iter().map(|name| serde_json::json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()).to_string())
                    }
                }
                Err(error) => ToolResult::failure(&call.id, error),
            };
        }
        let family_result = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .call_family_tool(&call.name, call.input.clone());
        if let Some(result) = family_result {
            return match result {
                Ok(content) => ToolResult::success(&call.id, content),
                Err(error) => ToolResult::failure(&call.id, error),
            };
        }
        let is_mcp_tool = self
            .mcp
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .definitions()
            .iter()
            .any(|tool| tool.name == call.name);
        if is_mcp_tool {
            // The lifecycle half of legacy's `mcp_progress` stream: `started`
            // before the request, `completed`/`failed` with `elapsedTimeMs`
            // after it (`client.ts:1841-1931`). The transport half is the
            // `notifications/progress` drain below. Gated on `stream` for the
            // same reason as those frames: only the stream-json session has a
            // frame channel, and every other format keeps a byte-identical
            // stdout.
            self.mcp_progress.clear();
            let identity = self
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .tool_progress_identity(&call.name);
            if self.stream {
                if let Some((server, native)) = &identity {
                    let started_frame =
                        Self::mcp_lifecycle_message(call, server, native, "started", None, 0.0);
                    self.mcp_progress.push(started_frame);
                }
            }
            let flag = Arc::new(AtomicBool::new(false));
            let watcher = Arc::clone(&flag);
            let token = cancel.clone();
            let done = Arc::new(AtomicBool::new(false));
            let watcher_done = Arc::clone(&done);
            let monitor = thread::spawn(move || {
                while !watcher_done.load(Ordering::Acquire) {
                    if token.check().is_err() {
                        watcher.store(true, Ordering::Release);
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let started = std::time::Instant::now();
            let result = self
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .call_cancelable(&call.id, &call.name, call.input.clone(), &flag);
            done.store(true, Ordering::Release);
            let _ = monitor.join();
            // Legacy forwards every server `notifications/progress` frame to the
            // tool loop's `onProgress` while the call is still running
            // (`client.ts:3095-3110`, shaped by
            // `McpProgressEvent::to_legacy_data`). A synchronous client can only
            // hand them over once the call settles, so they are drained here and
            // attached to the call's `Completion`; the executor yields them as
            // `tool_progress` frames before the result.
            //
            // Gated on `stream` because that is the only session shape with a
            // frame channel: a text run would have to drop them anyway, and
            // emitting on that path is an error.
            //
            // Each frame's `elapsed_time_seconds` is the call's own duration:
            // the per-notification arrival time is gone by the time this
            // synchronous seam can see the events. They are not run through the
            // 30 s throttle either — legacy's MCP `onProgress` is unthrottled
            // (`client.ts:3095-3110`), and each line carries a distinct
            // `progress` value a consumer must not lose.
            let events = self
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take_tool_progress(&call.name);
            if self.stream {
                self.mcp_progress.extend(events.into_iter().map(|event| {
                    streaming_tool_executor::ProgressMessage {
                        tool_use_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        elapsed_seconds: started.elapsed().as_secs_f64(),
                        mcp: Some(event.to_legacy_data()),
                    }
                }));
                if let Some((server, native)) = &identity {
                    let status = if result.is_ok() {
                        "completed"
                    } else {
                        "failed"
                    };
                    let terminal = Self::mcp_lifecycle_message(
                        call,
                        server,
                        native,
                        status,
                        Some(started.elapsed().as_millis() as u64),
                        started.elapsed().as_secs_f64(),
                    );
                    self.mcp_progress.push(terminal);
                }
            }
            match result {
                // `ToolResult::mcp` decides the wire shape: an MCP `content`
                // ARRAY stays an array (legacy's MCPTool mapper passes it
                // through — `MCPTool.ts:70-76`, `client.ts:2683-2690`), and the
                // `to_string()` that used to sit here flattened it into a JSON
                // string, which is how a server's already-decoded image block
                // reached the model as escaped text.
                Ok(value) => ToolResult::mcp(call.id.clone(), &value.content, value.is_error),
                Err(error) => ToolResult::failure(&call.id, error),
            }
        } else {
            // FileWrite/FileEdit/NotebookEdit must snapshot the original bytes
            // before mutating disk. The tool implementations then perform the
            // actual write. Backup failures are deliberately non-fatal, just
            // like the legacy FileHistory service.
            if matches!(call.name.as_str(), "Write" | "Edit" | "NotebookEdit") {
                let key = if call.name == "NotebookEdit" {
                    "notebook_path"
                } else {
                    "file_path"
                };
                if let Some(path) = call.input.get(key).and_then(serde_json::Value::as_str) {
                    // `FileEditTool.ts:425` / `FileWriteTool.ts:247` snapshot
                    // the IDE's diagnostics for the file BEFORE the tool
                    // mutates it, so the turn's `getNewDiagnostics` can tell
                    // new diagnostics from pre-existing ones. Notebook edits do
                    // not (legacy has no call in NotebookEditTool).
                    if matches!(call.name.as_str(), "Write" | "Edit")
                        && let Some(session) = &self.ide_diagnostics
                    {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_millis() as f64)
                            .unwrap_or(0.0);
                        session
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .before_file_edited(path, now_ms);
                    }
                    if let Some(history) = self.file_history.as_mut() {
                        let _ = history.track_edit(path);
                    }
                }
            } else if let Some(dialect) = shell_file_history_tool(&call.name)
                && let Some(command) = call
                    .input
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                && let Some(history) = self.file_history.as_mut()
            {
                // Legacy's `fileHistoryTrackEdit` runs before the edit; for a
                // shell call the targets are discovered from the command and
                // from any script body it runs (`bash rewrite.sh`, `bash -c`,
                // `Set-Content`, ...). Dynamic targets stay untracked. Backup
                // failures are non-fatal, like the legacy trigger.
                let _ = history.track_shell_mutation(dialect, command);
            }
            self.local
                .execute_with_turn_cancellation(call, cancel, progress)
        }
    }
}

/// Drop the Windows verbatim-device prefix from a path.
///
/// `canonicalize()` returns `\\?\C:\...` (and `\\?\UNC\server\share` for a
/// network path), which is a *different string* from the `C:\...` that
/// `current_dir()` and every user-written rule use. Nothing in
/// `attachments::normalize_path` removes it -- that is why the read-snapshot
/// bridge has its own `read_snapshot_key`. Shared here so the rule subject and
/// the rule roots cannot drift to different spellings.
fn windows_unverbatim(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) => std::borrow::Cow::Borrowed(rest),
        None => std::borrow::Cow::Borrowed(path),
    }
}

// ---------------------------------------------------------------------------
// settings.env startup wiring (src/utils/managedEnv.ts)
//
// `config::apply_safe_config_environment_variables` and
// `config::apply_config_environment_variables` carry the gating rules, the
// provider-reset leg and their unit tests; what lives here is the trust ORDERING,
// which is the part only a call site can express. The rule the split protects: a
// project-scoped `.claude/settings.json` — bytes somebody else committed into this
// directory — may only set `SAFE_ENV_VARS` until the workspace is trusted. See the
// three call sites in `run()` (stage 1, 2a, 2b).
// ---------------------------------------------------------------------------

/// The environment gates `filterSettingsEnv` composes (`managedEnv.ts:24-60`),
/// read live.
///
/// Reading them per call rather than once at startup is legacy's behaviour, not an
/// accident of this port: the JS version evaluates `process.env` inside those
/// predicates on every call too, so a stage-1 variable that introduces
/// `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` legitimately changes what stage 2
/// strips.
///
/// The CCD spawn-key snapshot (`managedEnv.ts:70-81,126-132`) stays `None`: this
/// port has no `claude-desktop` entrypoint to snapshot a host's environment for
/// (the only `CLAUDE_CODE_ENTRYPOINT` reads in `rust/` are the User-Agent and
/// client-surface ones in `api.rs`/`commit_attribution.rs`), which is what lane 7
/// recorded when it ported the field "for parity rather than use".
fn settings_env_filters() -> config::SettingsEnvFilters {
    config::SettingsEnvFilters::from_lookup(|name| std::env::var(name).ok())
}

/// One argument set for the post-trust stage, built the way the rest of `run()`
/// builds a settings read: `--settings` honoured, the process source selection,
/// the machine's policy sources. The pre-trust stage recomputes its policy
/// sources inside `apply_safe_config_environment_variables`, after the env legs
/// legacy's eligibility consult sees.
///
/// A `--settings` value that cannot be parsed is NOT an error here —
/// `validation::validate` already rejected the malformed-JSON case upstream with
/// `--settings contains invalid JSON`, and anything else the parse dislikes is
/// reported by the chain readers themselves. Skipping the apply keeps a startup
/// that legacy would have carried on from being bricked by an env stage that has
/// never been load-bearing for argument validity. The residual case (an
/// unresolvable `--settings` path) is wiring request WR-4: it now produces an
/// env-less startup instead of an error.
fn settings_env_arguments(
    options: &Options,
) -> Result<(
    config::SettingsPaths,
    Vec<config::SettingSource>,
    config::PolicySources,
)> {
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let enabled = config::enabled_setting_sources();
    let policy = config::local_policy_sources(&paths);
    Ok((paths, enabled, policy))
}

fn process_environment_snapshot() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os().collect()
}

fn restore_process_environment(snapshot: &[(std::ffi::OsString, std::ffi::OsString)]) {
    for (name, _) in std::env::vars_os() {
        if !snapshot.iter().any(|(saved, _)| saved == &name) {
            unsafe { std::env::remove_var(name) };
        }
    }
    for (name, value) in snapshot {
        unsafe { std::env::set_var(name, value) };
    }
}

/// Stage 1 — the PRE-TRUST apply. Trust-independent: legacy runs it from
/// commander's `preAction` for every action, so it takes no session predicate —
/// only `--settings`, which legacy's `eagerLoadSettings` (src/main.tsx:858 →
/// :505-507) has already loaded into the flag source by the time `init()` runs.
///
/// The `user`-source gate is INSIDE `apply_safe_config_environment_variables` (it
/// re-reads `allowed_setting_sources()` the way `isSettingSourceEnabled` does),
/// which is why this call site sits strictly after
/// `config::set_allowed_setting_sources` in `run()`.
fn apply_safe_settings_env(
    options: &Options,
    startup_environment: &startup_environment::StartupEnvironment,
) {
    let _guard = startup_environment.guard();
    let Ok(paths) = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())
    else {
        return;
    };
    let enabled = config::enabled_setting_sources();
    config::apply_safe_config_environment_variables(&paths, &enabled, &settings_env_filters());
}

/// Stage 2 — the POST-TRUST apply, full chain, no allowlist.
fn apply_full_settings_env(
    options: &Options,
    startup_environment: &startup_environment::StartupEnvironment,
) {
    let _guard = startup_environment.guard();
    let Ok((paths, enabled, policy)) = settings_env_arguments(options) else {
        return;
    };
    config::apply_config_environment_variables(&paths, &enabled, &policy, &settings_env_filters());
}

/// Fingerprint a key for display: first 4 chars + "…" + last 4 chars.
/// Never returns the key itself.
fn key_fingerprint(key: &str) -> String {
    if key.chars().count() <= 8 {
        "…".to_owned()
    } else {
        let first: String = key.chars().take(4).collect();
        let last: String = key
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("{first}…{last}")
    }
}

/// Run the explicit `--import-legacy-providers` flag (BLOCKERS B5 Option B).
///
/// `--from <dir>` names an explicit legacy source (the only path allowed when
/// `CODENESS_CONFIG_DIR` is pinned); without it, the source is
/// `CLAUDE_CONFIG_DIR` else `~/.codeness` and the isolated-home guard applies.
/// `--yes` skips the interactive confirmation for scripts.
///
/// Output names profiles (id/name/base_url) but shows keys only as
/// fingerprints — never the key itself. Legacy files are never touched
/// (asserted in `legacy_config::run_import_legacy_providers`).
fn run_import_legacy_providers_flag(from: &Option<std::path::PathBuf>, yes: bool) -> Result<()> {
    let allow_pinned = from.is_some();
    let target = legacy_config::resolve_import_target(allow_pinned)?;
    let legacy_root = match from {
        Some(path) => path.clone(),
        None => target.legacy_root.clone(),
    };
    let native_home = target.native_home.clone();
    legacy_config::ensure_distinct_import_roots(&legacy_root, &native_home)?;

    // Preview what would be imported, with keys as fingerprints only.
    let (credentials, global) = legacy_config::read_legacy_documents(&legacy_root);
    let import = legacy_config::import_legacy_providers(&credentials, &global)?;
    let profiles = import
        .settings_file
        .get("providers")
        .and_then(serde_json::Value::as_array);
    let providers = profiles.map(Vec::as_slice).unwrap_or(&[]);

    eprintln!(
        "Importing {} provider{} from {} into {}",
        providers.len(),
        if providers.len() == 1 { "" } else { "s" },
        legacy_root.display(),
        native_home.display(),
    );
    eprintln!(
        "Profiles will be written to {}/config.json",
        native_home.display()
    );
    eprintln!(
        "Keys will be written to {}/.credentials.json (0600)",
        native_home.display()
    );
    eprintln!(
        "Legacy files under {} will NOT be modified.",
        legacy_root.display()
    );
    for provider in providers {
        let id = provider
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        let name = provider
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(id);
        let base_url = provider.get("base_url").and_then(serde_json::Value::as_str);
        let key_note = import
            .secure_entries
            .iter()
            .find(|entry| entry.get("id").and_then(serde_json::Value::as_str) == Some(id))
            .map(|entry| {
                entry
                    .get("apiKey")
                    .and_then(serde_json::Value::as_str)
                    .map(key_fingerprint)
                    .unwrap_or_else(|| "no key".to_owned())
            })
            .unwrap_or_else(|| "no key".to_owned());
        match base_url {
            Some(url) => eprintln!("  {id} ({name}) {url} key={key_note}"),
            None => eprintln!("  {id} ({name}) key={key_note}"),
        }
    }

    if !yes {
        eprintln!("Proceed? [y/N]");
        use std::io::BufRead;
        let stdin = std::io::stdin();
        let mut input = String::new();
        stdin.lock().read_line(&mut input)?;
        let answer = input.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            eprintln!("Import cancelled.");
            return Ok(());
        }
    }

    let (profiles, keys) = legacy_config::run_import_legacy_providers(&legacy_root, &native_home)?;
    println!(
        "Imported {profiles} provider{} ({keys} key{}) into {}.",
        if profiles == 1 { "" } else { "s" },
        if keys == 1 { "" } else { "s" },
        native_home.display(),
    );
    Ok(())
}

/// `getIsNonInteractiveSession()` as `run()` can evaluate it where legacy's first
/// headless call sits: `-p`/`--print`, `--init-only`, `--sdk-url`, or a stdout
/// that is not a terminal (`src/main.tsx:806-809`).
///
/// `--sdk-url` is a presence test, not a truthiness test: legacy's raw scan is
/// `arg.startsWith('--sdk-url')`, so even an empty value selects the headless
/// session. [`Options::sdk_url_enabled`] is the stricter "has a usable URL"
/// question the promotion path asks; this predicate keeps legacy's spelling.
fn session_is_non_interactive(options: &Options, stdout_is_terminal: bool) -> bool {
    options.print || options.init_only || options.sdk_url.is_some() || !stdout_is_terminal
}

/// Legacy `initializeEntrypoint` (`src/main.tsx:517-544`): an explicit
/// `CLAUDE_CODE_ENTRYPOINT` always wins; an `mcp serve` invocation is `mcp`; a
/// `CLAUDE_CODE_ACTION` run is `claude-code-github-action`; every other process
/// is `sdk-cli` when non-interactive and `cli` otherwise.
///
/// Many downstream readers key on this variable — the user agent
/// (`src/utils/http.ts:18-35`), the internal beta gate
/// (`src/utils/betas.ts:234-359`), the attribution client surface, and
/// `getBuiltInAgents()`'s SDK exclusion — so it has to be set before any
/// dispatch, exactly where legacy sets it.
fn initialize_entrypoint(argv: &[String]) {
    if std::env::var_os("CLAUDE_CODE_ENTRYPOINT").is_some() {
        return;
    }
    // SAFETY: called at process startup, before any session or worker thread
    // exists — the same window legacy writes this variable in.
    unsafe { std::env::set_var("CLAUDE_CODE_ENTRYPOINT", entrypoint_for(argv)) };
}

fn entrypoint_for(argv: &[String]) -> &'static str {
    let args = argv.get(1..).unwrap_or_default();
    if let Some(index) = args.iter().position(|argument| argument == "mcp")
        && args
            .get(index + 1)
            .is_some_and(|argument| argument == "serve")
    {
        return "mcp";
    }
    if std::env::var("CLAUDE_CODE_ACTION")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    {
        return "claude-code-github-action";
    }
    if argv_is_non_interactive(argv) {
        "sdk-cli"
    } else {
        "cli"
    }
}

/// The raw-argv half of legacy's `isNonInteractive` (`src/main.tsx:806-809`).
/// It exists only to choose the entrypoint before clap parses, so it replicates
/// the four token tests literally instead of reading [`Options`].
fn argv_is_non_interactive(argv: &[String]) -> bool {
    let args = argv.get(1..).unwrap_or_default();
    args.iter().any(|argument| {
        argument == "-p"
            || argument == "--print"
            || argument == "--init-only"
            || argument.starts_with("--sdk-url")
    }) || !io::stdout().is_terminal()
}

/// Disclose the settings documents this session refused to load, on the one
/// surface legacy discloses them on: the interactive one.
///
/// `non_interactive` is legacy's own term (`src/main.tsx:806-809`, the value that
/// gates its dialog at `:2331`), computed by the caller from
/// [`session_is_non_interactive`] — the port's implementation of the same
/// predicate — and not re-derived here so the two cannot drift.
///
/// ## What this does, and the three things it deliberately is not
///
///   * **It speaks only where legacy speaks.** Legacy's site is
///     `if (!isNonInteractiveSession) { const {errors} = getSettingsWithErrors();
///     const nonMcpErrors = errors.filter(e => !e.mcpErrorMetadata); if
///     (nonMcpErrors.length > 0) await launchInvalidSettingsDialog(...) }`
///     (`src/main.tsx:2329-2343`). A `-p` or piped run takes none of it: legacy's
///     headless path reads settings errors nowhere (`src/cli/print.ts`, r58-secfix's
///     finding), and `tests/api_key_helper_trust_fixture.rs::
///     a_corrupt_arm_is_indistinguishable_from_no_settings_at_all` (`:1034-1086`)
///     pins a schema-invalid `-p --output-format json` run as byte-identical on
///     stdout+stderr to a no-settings run. Both arms of that pin stay untouched
///     here because this function is not called on that path at all — see the call
///     site in `run` for where it sits.
///   * **It is stderr, not a dialog.** This tree has `InvalidSettingsDialog`'s
///     *content* (`config::settings_error_lines` + the verbatim skip notice, both
///     pinned against the legacy source) but not the Ink component, and its
///     two-way choice ("Exit and fix manually" `InvalidSettingsDialog.tsx:59-60`,
///     "Continue without these settings" `:62-63`) has no TUI surface to live on.
///     The recorded precedent for exactly this substitution is the permission-mode
///     notification at the top of `run` ("The Rust TUI has no notification queue
///     yet, so stderr carries it — visible, not a second stdout protocol
///     surface"), and `config::report_settings_errors`' own doc names the same
///     four legacy surfaces this stands in for.
///   * **It does not change the exit code.** Legacy's rc-1 is the human's dialog
///     choice (`main.tsx:2339` `onExit: () => gracefulShutdownSync(1)`), never an
///     automatic response to a refusal; aborting on the user's behalf would both
///     take away the choice this CLI cannot present and deny a report they asked
///     for because an unrelated file has one stale key in it.
///   * **It does not re-filter for MCP errors.** Legacy drops errors carrying
///     `mcpErrorMetadata` because those are MCP-config problems that do NOT
///     invalidate the settings document (`main.tsx:2333` comment: "MCP config
///     errors don't block settings from loading, so exclude them"), and that
///     metadata is attached only by `src/services/mcp/config.ts:1315+`. The port's
///     `config::ValidationError` has no `mcp_error_metadata` field and its MCP
///     config validation reports through a different channel, so there is nothing
///     here for the filter to remove; inventing one would filter real refusals.
///
/// Dedup is `report_settings_errors`'s, per distinct set of lines, so a session
/// that loads the same refused document twice says it once.
fn report_settings_refusals_for_surface(
    refusals: &[config::ValidationError],
    non_interactive: bool,
) {
    if let Some(report) = settings_refusal_report(refusals, non_interactive) {
        config::report_settings_errors(&report);
    }
}

/// The disclosure decision, split from the printing so the gate — the part that
/// keeps legacy's silent headless mode silent — is testable without a terminal.
///
/// `Some` means "say it", and carries the payload; `None` means silence. Taking
/// `non_interactive` as an argument rather than reading `is_terminal()` here is
/// the same seam [`session_is_non_interactive`]'s own test uses, and it is what
/// makes the headless arm assertable at all: this crate has no PTY harness, so no
/// spawned-binary test can ever produce `stdout_is_terminal == true`.
fn settings_refusal_report(
    refusals: &[config::ValidationError],
    non_interactive: bool,
) -> Option<config::SettingsWithErrors> {
    if non_interactive || refusals.is_empty() {
        return None;
    }
    Some(config::SettingsWithErrors {
        // Only the refusals are news; the document is already in `sandbox_merged`.
        settings: serde_json::Value::Null,
        errors: refusals.to_vec(),
    })
}


































































































































































































































































































































/// Stage 2a — legacy's non-interactive applies (`src/main.tsx:1958-1971`,
/// `:2591-2599`): compatible `-p`/piped mode has implicit trust, so the enabled
/// settings chain runs for it before provider resolution. Strict automation
/// removes project/local sources from that chain when trust is absent.
fn apply_full_settings_env_for_implicit_trust(
    options: &Options,
    startup_environment: &startup_environment::StartupEnvironment,
) {
    if session_is_non_interactive(options, io::stdout().is_terminal()) {
        apply_full_settings_env(options, startup_environment);
    }
}

/// Whether a hook may execute right now. Three states rather than a bool
/// because "trust has not been asked yet" is a different answer from "the user
/// said no" and from "this session has trust": only the middle one is a denial,
/// and a runner must be able to tell a caller that it refused.
///
/// It is deliberately NOT `config::TrustOutcome`: that type answers "should the
/// dialog be shown", it has no post-answer state (legacy's
/// `setSessionTrustAccepted`, `bootstrap/state.ts:1321`), and a subsystem
/// reaching the third type of question would then be forced to
/// re-derive it from the first. The mapping is one place —
/// [`trust_gate_for_outcome`] — so the two cannot drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrustGate {
    /// Hooks execute. Either trust is persisted for this directory, or the
    /// session is the kind legacy treats as implicitly trusted.
    Allowed,
    /// Legacy `shouldSkipHookDueToTrust()` returned true (`utils/hooks.ts:286-296`):
    /// an interactive session whose trust dialog has not been answered yet.
    Deferred,
    /// An interactive session that will never be granted trust — the dialog
    /// was declined (`TrustAnswer::Exit` exits 1, `Cancel` exits 0) or
    /// suppressed by `IS_DEMO`/`CLUBBIT`, which legacy's own trust-predicate
    /// callers treat as untrusted for a directory with no persisted entry.
    Blocked,
}

/// Fail-closed: a registry that never had its gate set must not run a hook.
/// `run()` writes the real value immediately after `ToolRegistry::open`.
impl Default for TrustGate {
    fn default() -> Self {
        TrustGate::Blocked
    }
}

/// Legacy's `has_effective_trust`-shaped predicate for the ONE call site that
/// knows a `TrustOutcome`: `checkHasTrustDialogAccepted() ||
/// getSessionTrustAccepted() || getIsNonInteractiveSession()`
/// (`services/analytics/growthbook.ts:501-504`, and the same expression at
/// `:621-622`, `firstPartyEventLoggingExporter.ts:540`, `bigqueryExporter.ts:87`).
///
/// The hook-gate mapping is the single one below; `post_dialog_env_should_apply`
/// is the env consumer's separate, already-ratified answer for the same enum.
/// [`TrustGate`] and this function exist because the two consumers need
/// different things from `Skipped(DemoMode)`/`Skipped(ClaudeBit)`.
fn trust_gate_for_outcome(
    outcome: &config::TrustOutcome,
    persisted: impl FnOnce() -> bool,
) -> TrustGate {
    if config::has_effective_trust(outcome) {
        return TrustGate::Allowed;
    }
    match outcome {
        // `IS_DEMO`/`CLUBBIT` skip the DIALOG, not the trust check. Legacy's
        // predicate is `checkHasTrustDialogAccepted() || getSessionTrustAccepted()
        // || getIsNonInteractiveSession()` (growthbook.ts:501-504), and neither of
        // the first two is satisfied by a demo/claubit skip: `CLUBBIT` wraps the
        // whole trust block including its own `setSessionTrustAccepted(true)`
        // (`interactiveHelpers.tsx:131`, `:144`), and `IS_DEMO` returns before both
        // (`:105-108`). So the persisted lookup is what answers, and this re-consults
        // it rather than inheriting `has_effective_trust`'s deliberately
        // fail-closed answer for that pair (ratified for the ENV consumer at
        // `config.rs:5041-5045`; the hook gate stays on legacy's side of it).
        //
        // `persisted` is injected lazily — the same shape `resolve_workspace_trust`
        // takes its `env` (`config.rs:5011`) — so a Trusted or NeedsPrompt start
        // costs no config read, and so the arms below are assertable without a
        // home directory.
        config::TrustOutcome::Skipped(reason) => {
            let demo_or_claubbit = matches!(
                reason,
                config::TrustSkipReason::DemoMode | config::TrustSkipReason::ClaudeBit
            );
            if demo_or_claubbit && persisted() {
                TrustGate::Allowed
            } else {
                TrustGate::Blocked
            }
        }
        // Unreachable from the post-dialog setter — that one exits the process on
        // both declines (`TrustAnswer::Exit` → 1, `Cancel` → 0,
        // `TrustDialog.tsx:157-160`, `:198`, `:240`) — so this arm is the
        // fail-closed default for a caller that never asked.
        config::TrustOutcome::NeedsPrompt { .. } => TrustGate::Blocked,
        config::TrustOutcome::Trusted => TrustGate::Allowed,
    }
}

/// Whether the startup hook has to run at the POST-DIALOG position.
///
/// `run()` calls `run_session_start_hook` twice — once at the normal position
/// after the registry opens, and once in the post-dialog block. Since the trust
/// dialog now runs BEFORE the registry, the first position is already
/// post-dialog for every acceptance that wrote its project key; the one case it
/// cannot see is a HOME-directory acceptance, whose trust is session-only
/// (`TrustDialog.tsx:174-178`). There the first gate is `Deferred`, and this is
/// what makes good on the skipped call. Legacy runs the startup hook exactly
/// once (`main.tsx:2443` xor `:2583` xor `:2613`, all mutually exclusive), and a
/// second firing would inject the hook's system message twice.
///
/// Split out because the pair it decides over is not observable from a test
/// otherwise — reaching it needs a terminal and a human. Same reason
/// `post_dialog_env_should_apply` and `mark_project_trusted` exist.
///
/// `allowed_at_first_position` is the gate's state, not a record that a command
/// ran: when it was open the first `run_session_start_hook` call was reached (and
/// did nothing if the hook list was empty), so re-firing is unnecessary; when it
/// was closed the call was refused, and this is what makes good on it.
fn startup_hook_should_refire(allowed_at_first_position: bool, allowed_after_dialog: bool) -> bool {
    !allowed_at_first_position && allowed_after_dialog
}

/// The persisted half of legacy's trust predicate, read independently of the
/// dialog decision. `utils/config.ts:742-780` — the project key plus cwd's
/// ancestor chain. Session trust is excluded: this port keeps none
/// (`main.rs`'s `resolve_workspace_trust_at_startup` passes `false` for it), so
/// there is no second term to consult.
fn persisted_trust_for_cwd() -> bool {
    // One implementation of the persisted-trust lookup lives in the
    // `workspace_trust` seam (`permissions.rs:39` declares it); this wrapper
    // keeps the prompt-side call sites on the same answer instead of holding a
    // second copy that can drift.
    crate::permissions::workspace_trust::persisted_trust_for_cwd().is_trusted()
}

/// The first hook-gate evaluation, taken immediately after
/// `ToolRegistry::open` and therefore after the trust dialog resolved.
/// `resolve_workspace_trust_at_startup` runs BEFORE the registry, so a declined
/// dialog has already exited without spawning an MCP child or loading a hook.
///
/// This is still legacy's own predicate at the remaining moment it can matter:
/// a home-directory acceptance is session-only (`TrustDialog.tsx:174-178`) and
/// this port persists no session trust, so `checkHasTrustDialogAccepted()`
/// answers false even though the dialog was accepted. That one case comes back
/// [`TrustGate::Deferred`], the hook at `run_session_start_hook` is skipped, and
/// the post-dialog block flips the gate from the in-memory `Trusted` outcome and
/// re-fires it exactly once. A non-home acceptance wrote the key before the
/// registry opened, so it is `Allowed` here and the re-fire is a no-op.
///
/// `persisted` is injected so the arms are assertable without a home directory,
/// and the `Allowed` arm must be provable not to consult it at all.
fn trust_gate_before_dialog(
    options: &Options,
    stdout_is_terminal: bool,
    persisted: impl FnOnce() -> bool,
) -> TrustGate {
    // `session_is_non_interactive` is the port's ONE implementation of
    // legacy's flag — `-p`, or a stdout that is not a TTY (`src/main.tsx:806-809`,
    // which reads `process.stdout.isTTY`, NOT stdin). Reusing that seam rather than
    // re-deriving it is what keeps `-p`/stream-json untouched: legacy's
    // non-interactive branch returns `false` from the skip predicate, i.e. run.
    // Short-circuited FIRST, before any file read, because a headless run must not
    // even pay for the lookup it is going to ignore.
    if session_is_non_interactive(options, stdout_is_terminal) {
        return TrustGate::Allowed;
    }
    if persisted() {
        return TrustGate::Allowed;
    }
    TrustGate::Deferred
}

/// Legacy's `shouldSkipHookDueToTrust()` (`utils/hooks.ts:286-296`) — the
/// centralized hook gate, whose own comment reads "SECURITY: ALL hooks require
/// workspace trust in interactive mode. This centralized check prevents RCE
/// vulnerabilities for all current and future hooks." Consulted at `:1994`
/// (every event through the one executor), `:3031`, `:4597` (statusLine) and
/// `:4687` (fileSuggestion).
fn hooks_may_run(gate: TrustGate) -> bool {
    // The mapping is total and explicit — `matches!(gate, Allowed)` would read
    // the same and hide which two states are refusals.
    match gate {
        TrustGate::Allowed => true,
        TrustGate::Deferred | TrustGate::Blocked => false,
    }
}

/// The trust outcome the post-dialog apply has to respect. Split out from the call
/// so the skip rule is assertable without a terminal — the same reason
/// `mark_project_trusted` exists.
///
/// Legacy's interactive site is `src/interactiveHelpers.tsx:184`, which sits
/// AFTER the `CLUBBIT`-gated trust block (that guard closes at :171) but INSIDE
/// the function's `IS_DEMO` early return (:105-108). So demo mode never gets the
/// full chain at this site and `CLUBBIT` always does. `NeedsPrompt` can only be
/// observed by a caller that has not run the dialog, so it is fail-closed.
fn post_dialog_env_should_apply(trusted: &config::TrustOutcome) -> bool {
    match trusted {
        config::TrustOutcome::Trusted => true,
        // Only `IS_DEMO` suppresses it. `ClaudeBit`'s guard closes before
        // legacy's apply, and `NonInteractive` is already served by stage 2a —
        // legacy's own answer for a headless session is "apply" either way
        // (main.tsx:1971, :2599), so a caller that ever routes one here gets the
        // parity answer instead of a silent gap.
        config::TrustOutcome::Skipped(reason) => {
            !matches!(reason, config::TrustSkipReason::DemoMode)
        }
        config::TrustOutcome::NeedsPrompt { .. } => false,
    }
}

/// Legacy's `originalCwd`: `realpathSync(cwd())`, falling back to the raw cwd
/// when realpath throws.
///
/// The fallback is not decoration — legacy documents it for File Provider
/// mounts that return EPERM on a per-component `lstat`
/// (`src/bootstrap/state.ts:263-276`), and a canonicalization failure here must
/// not become a startup failure either.
///
/// Why the roots need this spelling: `Workspace::new` canonicalizes its root,
/// and every subject the file rules see is therefore derived from a canonical
/// path. Raw `current_dir()` on Windows can name the same directory with an 8.3
/// short component (`C:\Users\ADMINI~1\...`) where the canonical form is long
/// (`C:\Users\Administrator\...`), and the two then share no prefix —
/// `posix_relative` escapes with `../`, the caller rejects it, and every
/// relative `Read(...)`/`Edit(...)` rule silently matches nothing. Aligning both
/// sides on the canonical form is what makes the rule evaluate at all.
/// Legacy's first-run workspace-trust gate (`src/main.tsx:2224`, whose
/// `if (!isNonInteractiveSession) { … showSetupScreens … }` is what makes an
/// untrusted interactive start prompt before anything trust-gated runs).
///
/// Called BEFORE `ToolRegistry::open` on the interactive flow, so the answer
/// exists before the registry connects MCP servers (which spawn children and
/// run `headersHelper`) and before `run_session_start_hook` can run. That is
/// legacy's order: `showSetupScreens` (`src/main.tsx:2247`) precedes
/// `prefetchAllMcpResources` (`:2417`) and the SessionStart hook (`:2443`).
/// The `--print` and stream-input paths return before this call and are
/// answered `Skipped(NonInteractive)` by the CALLER; `resolve_workspace_trust`
/// still evaluates its own skip conditions, so anything else that reached here
/// would be skipped rather than prompted.
///
/// WHAT ACCEPTING DOES:
/// * It WRITES. A non-home acceptance sets `hasTrustDialogAccepted: true` on the
///   project key, so the next run resolves to `Trusted` and the dialog does not
///   appear again. That is real, observable behaviour, not a stub.
/// * It GATES the startup subsystems. A declined dialog exits here, before
///   `ToolRegistry::open` connects a single MCP server or loads a hook, and an
///   accepted one writes the key the registry's hook gate reads. The
///   `apiKeyHelper` executor is gated independently on the same persisted key
///   (`auth.rs` → `api_key_helper_gate`, legacy `utils/auth.ts:550-560`), which
///   covers the credential retrieval legacy's analytics client would do.
/// * Home-directory acceptance grants nothing at all: `TrustDialog.tsx:174-178`
///   keeps that in session memory, and this port keeps no
///   `getSessionTrustAccepted()` state, so there is nothing to write. The
///   returned `Trusted` is what lets this same process's MCP connection and
///   hooks proceed; persistence is deliberately skipped.
///
/// NO PARAMETER, and why that is not an oversight: legacy's flag is the four-term
/// OR at `src/main.tsx:806-809` (`--print`, `--init-only`, `--sdk-url`, or
/// `!process.stdout.isTTY`). The caller's `interactive_flow` guard has already
/// excluded `--print` and piped stream input; every term but the last is settled
/// before this function runs, so here the predicate reduces to
/// `!io::stdout().is_terminal()`. Recomputing that inside rather than taking an
/// argument keeps this function off the headless path entirely.
fn resolve_workspace_trust_at_startup() -> Result<config::TrustOutcome> {
    let paths = config::SettingsPaths::resolve()?;
    let defaults = config::default_global_config();
    let file = paths.codeness_home.join("config.json");
    let backup = paths.codeness_home.join("backups");
    let global = config::load_global_config(&file, &defaults, &backup, 0).config;

    // The key trust is persisted under is the GIT-ROOT form, not the raw cwd —
    // the same shape `context.rs:201` already uses.
    let cwd = legacy_resolved_cwd().unwrap_or(std::env::current_dir()?);
    let git_root = prompt_memory::canonical_git_root(&cwd);
    let project_path = config::project_path_for_config(&cwd, Some(&git_root));

    // `session_trust_accepted` is false because this port keeps no
    // `getSessionTrustAccepted()` (`bootstrap/state.ts:1321`). It is the FIRST
    // term of legacy's precedence, so `Trusted` here can only come from the
    // persisted project key — which is why acceptance has to write.
    //
    // The SECOND argument was a hardcoded `false` until this fix, and that literal
    // was the hang: `resolve_workspace_trust` answers
    // `Skipped(TrustSkipReason::NonInteractive)` for it — legacy's own "no prompt
    // and no persisted write" path (`config.rs:5013-5015`, doc at `:4950-4959`) —
    // so with the flag pinned false an untrusted session with a redirected stdout
    // fell past the skip to `NeedsPrompt` and rendered a dialog legacy never shows
    // it. The dialog's `poll(200ms)` on a non-tty stdin reports "no event" forever
    // without erroring, so the paint loop repainted until the process was killed
    // (measured: rc=124, 66,908 bytes of the same frame in 30 s). Legacy keys the
    // flag on STDOUT — `src/main.tsx:806-809` — and the gate at `:2224` therefore
    // skips the setup screens on that shape (measured: legacy exits 0, silent).
    let outcome = config::resolve_workspace_trust(
        &global,
        &cwd,
        &project_path,
        false,
        !io::stdout().is_terminal(),
        config::home_dir().as_deref(),
        |name| std::env::var(name).ok(),
    );
    let is_home_dir = match outcome {
        config::TrustOutcome::NeedsPrompt { is_home_dir } => is_home_dir,
        // Already trusted, or skipped for a stated reason: the CALLER needs the
        // reason itself, because `Skipped(DemoMode)` suppresses the post-trust env
        // apply (interactiveHelpers.tsx:105-108 returns before :184) while
        // `Skipped(ClaudeBit)` does not (that guard closes at :171).
        config::TrustOutcome::Trusted | config::TrustOutcome::Skipped(_) => return Ok(outcome),
    };

    let mut dialog = tty::trust_dialog::TrustDialog::new(cwd.to_string_lossy());
    match tty::trust_dialog::run(&mut io::stdout(), &mut dialog)? {
        tty::trust_dialog::TrustAnswer::Accept => {}
        // `onChange('exit')` and `Select`'s `onCancel` both exit 1
        // (`TrustDialog.tsx:157-160`, `:240`).
        tty::trust_dialog::TrustAnswer::Exit => std::process::exit(1),
        // The `confirm:no` keybinding — Esc — exits 0 (`:198`). Two different
        // statuses from two "no"s, which is why the dialog returns three answers.
        tty::trust_dialog::TrustAnswer::Cancel => std::process::exit(0),
    }

    // A dialog answered `Accept` is this port's equivalent of legacy's "trust
    // dialog is accepted" state at interactiveHelpers.tsx:180-184, so BOTH exits
    // below report `Trusted` — including the home-directory one, where legacy
    // holds trust in session memory (`TrustDialog.tsx:174-178`) rather than on
    // disk but still applies the full environment.
    if is_home_dir {
        return Ok(config::TrustOutcome::Trusted);
    }
    config::update_global_config(&file, &defaults, Some(&paths.backup_dir()), |current| {
        *current = mark_project_trusted(current, &project_path)?;
        Ok(())
    })?;
    Ok(config::TrustOutcome::Trusted)
}

/// The write an acceptance performs: `projects[project_path].hasTrustDialogAccepted
/// = true`, merged into whatever that project entry already held.
///
/// `TrustDialog.tsx:177` is `saveCurrentProjectConfig(current => ({...current,
/// hasTrustDialogAccepted: true}))`, so the spread is the contract — a project
/// with other keys must keep them. Split out from
/// [`resolve_workspace_trust_at_startup`] so the shape is assertable without a
/// terminal: the dialog is the only part of that gate a test here cannot drive.
fn mark_project_trusted(
    global: &serde_json::Value,
    project_path: &str,
) -> Result<serde_json::Value> {
    let mut updated = global.clone();
    let object = updated
        .as_object_mut()
        .context("the global config is not an object")?;
    let projects = object
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}));
    let entry = projects
        .as_object_mut()
        .context("`projects` is not an object")?
        .entry(project_path.to_owned())
        .or_insert_with(config::default_project_config);
    entry["hasTrustDialogAccepted"] = serde_json::json!(true);
    Ok(updated)
}


















































































































































































































































































































































































































































fn legacy_resolved_cwd() -> Option<std::path::PathBuf> {
    let raw = std::env::current_dir().ok()?;
    Some(
        raw.canonicalize()
            .map(|path| {
                std::path::PathBuf::from(windows_unverbatim(&path.to_string_lossy()).into_owned())
            })
            // A path that is not valid UTF-8 after canonicalizing is as unusable
            // here as `FilePathRoots::new` already considers a non-UTF-8 cwd.
            .unwrap_or(raw),
    )
}

/// The two GrowthBook halves of the per-message tool-result budget, read from
/// a merged settings document's `cachedGrowthBookFeatures`
/// (`toolResultStorage.ts:414-434` and `:447-461`).
///
/// `tengu_hawthorn_steeple` gates provisioning with legacy's JS truthiness
/// (`if (!enabled) return undefined`), so only `false`/`0`/`""`/`null`/absent
/// disable it. `tengu_hawthorn_window` becomes the limit override only when it
/// is a JSON number; the finite/positive check itself lives in
/// [`tools::tool_result_budget::get_per_message_budget_limit`], mirroring
/// legacy's `typeof override === 'number' && Number.isFinite(override) &&
/// override > 0`.
fn budget_gates_from_settings(merged: &serde_json::Value) -> (bool, Option<f64>) {
    let cached = merged.get("cachedGrowthBookFeatures");
    let enabled = cached
        .and_then(|features| features.get("tengu_hawthorn_steeple"))
        .is_some_and(crate::sandbox::js_truthy);
    let limit_override = cached
        .and_then(|features| features.get("tengu_hawthorn_window"))
        .and_then(serde_json::Value::as_f64);
    (enabled, limit_override)
}

/// `getToolResultsDir()` (`toolResultStorage.ts:104-106`) for this process:
/// `legacy getProjectDir(getOriginalCwd())/getSessionId()/tool-results`.
///
/// Resolve the persistent destination after the session id is bound. Private
/// sessions supply their own destination instead; computing either path does
/// not create the directory.
fn tool_result_budget_dir() -> Option<std::path::PathBuf> {
    let home = session::legacy_config_home().ok()?;
    let cwd = legacy_resolved_cwd()?;
    Some(mcp::tool_results_dir(
        &session::legacy_project_dir(&home, &cwd),
        &api::process_session_id(),
    ))
}

/// One faithful port of legacy's `initialPermissionModeFromCLI`
/// (`permissionSetup.ts:689-801`) plus the availability half of
/// `setupPermissionModeIfNeeded` (`:939-943`). Four call sites used to open-code
/// the CLI-mode conversion independently (`run`, the TUI seed, `collect`,
/// `tool_permissions`), and none of them consulted `--dangerously-skip-permissions`
/// or the settings disable — every site had to drift by construction.
///
/// Precedence, in legacy's push order:
///   1. `--dangerously-skip-permissions` pushes `bypassPermissions` FIRST
///      (`:725-727`), so it outranks an explicit `--permission-mode`.
///   2. explicit `--permission-mode` (`:728-742`).
///   3. `settings.permissions.defaultMode` (`:743-773`) — VALIDATED, NOT APPLIED.
///      `config.rs` checks the value against `PERMISSION_MODES` and emits its
///      custom tip, and no mode consumer reads the key: this resolver takes only
///      `permissions.disableBypassPermissionsMode` out of the block. The deferral
///      used to point at a test named
///      `settings_default_mode_is_the_next_increment`, which does not exist and
///      never did; it is pinned by real tests now —
///      `an_explicit_flag_outranks_a_settings_default_mode`,
///      `adding_a_settings_default_mode_changes_no_existing_outcome` and
///      `a_settings_default_mode_is_the_schema_spelling_set_not_the_cli_parser`
///      below, plus `tests/permission_mode_fixture.rs` at the binary surface. The
///      reason recorded at the time still holds (`docs/rust-rewrite/PROGRESS.md:683-685`:
///      "it changes behavior for every user with settings.permissions.defaultMode
///      set. Needs its own increment with black-box fixtures"), and closing it is
///      a WIDENING change with three conditions, each pinned by a test that
///      survives a correct fix and fails a wrong one: push it LAST (after DSP and
///      after `--permission-mode`, per `:725-773`, so a flag always outranks it);
///      match the five exact schema spellings rather than
///      `PermissionMode::parse`, which also accepts the kebab-case CLI aliases and
///      would grant a mode legacy's own schema rejects; and keep the
///      `CLAUDE_CODE_REMOTE` ignore at `:748-759`, the arm that stops
///      `bypassPermissions` from settings silently granting full access remotely.
///      It is still NOT wired here because two surfaces in files this increment
///      does not own state the gap as fact — the `codeness permissions` help text
///      (`commands.rs`, "is not applied by the resolver at all") and
///      `tests/permissions_report_fixture.rs::settings_default_mode_is_not_reported_because_the_resolver_does_not_apply_it`
///      — so landing it needs those two edits in the same commit, not after it.
/// Then the first pushed mode that is not disabled wins (`:777-796`); bypass is
/// disabled by the GrowthBook gate `tengu_disable_bypass_permissions_mode` or
/// by `settings.permissions.disableBypassPermissionsMode === "disable"`.
///
/// DIVERGENCE (recorded, not silent): the GrowthBook half reads `false` here.
/// Legacy reads a process-cached gate value (`:700-701`, explicitly
/// `CACHED_MAY_BE_STALE`) and this port has no GrowthBook client; the
/// injectable parameter keeps the disabled text in place for when one lands.
#[derive(Debug)]
struct ResolvedPermissionMode {
    mode: permissions::PermissionMode,
    /// `isBypassPermissionsModeAvailable` (`permissionSetup.ts:939-943`):
    /// `(mode is bypass || --allow-dangerously-skip-permissions) and not
    /// disabled`. Gates whether shift-tab can REACH bypass interactively —
    /// distinct from the resolved mode itself.
    bypass_available: bool,
    /// Separate from Shift+Tab availability: a local human may explicitly opt in.
    interactive_bypass_allowed: bool,
    /// Legacy `permissionModeNotification` (main.tsx:2888-2894). The TUI has no
    /// notification queue ported yet, so `run()` prints it to stderr; headless
    /// `-p` keeps it computed-but-unshown, matching a REPL that never renders.
    notification: Option<String>,
}

fn resolve_permission_mode(
    options: &Options,
    merged_settings: &serde_json::Value,
    // Injectable GrowthBook half; `false` until a gates client exists.
    growthbook_disable_bypass: bool,
) -> Result<ResolvedPermissionMode> {
    resolve_permission_mode_for_environment(
        options,
        merged_settings,
        growthbook_disable_bypass,
        tty::bypass_remote_environment(),
    )
}

fn resolve_permission_mode_for_environment(
    options: &Options,
    merged_settings: &serde_json::Value,
    growthbook_disable_bypass: bool,
    remote_environment: bool,
) -> Result<ResolvedPermissionMode> {
    let permissions_block = merged_settings.get("permissions");
    let settings_disable_bypass = permissions_block
        .and_then(|p| p.get("disableBypassPermissionsMode"))
        .and_then(serde_json::Value::as_str)
        == Some("disable");
    let bypass_disabled = growthbook_disable_bypass || settings_disable_bypass;
    let notification = if bypass_disabled {
        // Legacy picks the text by WHICH disabler fired (`:779-790`); the
        // settings arm is the only reachable one while the gate reads false.
        Some(if growthbook_disable_bypass {
            "Bypass permissions mode was disabled by your organization policy".to_owned()
        } else {
            "Bypass permissions mode was disabled by settings".to_owned()
        })
    } else {
        None
    };

    // orderedModes: DSP first, then the explicit CLI flag (`:725-742`).
    // `settings.permissions.defaultMode` is deliberately NOT pushed here — see
    // the precedence note on `resolve_permission_mode` and the three pins at the
    // end of this module. A probe that pushed it FIRST, parsed with
    // `PermissionMode::parse`, was run and measured: it turned
    // `an_explicit_flag_outranks_a_settings_default_mode`,
    // `adding_a_settings_default_mode_changes_no_existing_outcome`,
    // `a_settings_default_mode_is_the_schema_spelling_set_not_the_cli_parser`,
    // three of the five tests in `tests/permission_mode_fixture.rs`, AND
    // `tests/permissions_report_fixture.rs::
    // settings_default_mode_is_not_reported_because_the_resolver_does_not_apply_it`
    // red (`plan mode: true` vs the asserted `false`). That last file belongs to
    // another increment, which is the concrete reason the wire cannot land here
    // alone: it is a cross-file change, and landing only this half would leave a
    // passing test asserting the opposite of what the code now does.
    let mut ordered = Vec::new();
    if options.dangerously_skip_permissions {
        ordered.push(permissions::PermissionMode::BypassPermissions);
    }
    if let Some(cli) = options.permission_mode {
        ordered.push(match cli {
            PermissionMode::Default => permissions::PermissionMode::Default,
            PermissionMode::AcceptEdits => permissions::PermissionMode::AcceptEdits,
            PermissionMode::Plan => permissions::PermissionMode::Plan,
            PermissionMode::BypassPermissions => permissions::PermissionMode::BypassPermissions,
            PermissionMode::DontAsk => permissions::PermissionMode::DontAsk,
            PermissionMode::Auto => permissions::PermissionMode::Auto,
        });
    }

    // First valid mode wins; bypass steps over when disabled (`:777-796`).
    let mut mode = permissions::PermissionMode::Default;
    for candidate in ordered {
        if candidate == permissions::PermissionMode::BypassPermissions && bypass_disabled {
            continue;
        }
        mode = candidate;
        break;
    }
    if mode == permissions::PermissionMode::Auto {
        // The pre-increment `run()` bail (`:220`) and `tool_permissions`' arm
        // agreed on this text; the resolver inherits both.
        bail!("permission mode auto requires an approval engine");
    }
    let bypass_available = (mode == permissions::PermissionMode::BypassPermissions
        || options.allow_dangerously_skip_permissions)
        && !bypass_disabled;
    let remote = options.remote.is_some() || options.sdk_url_enabled() || remote_environment;
    Ok(ResolvedPermissionMode {
        mode,
        bypass_available,
        interactive_bypass_allowed: !bypass_disabled && !remote,
        notification,
    })
}




















































































































































































































































































































































fn tool_permissions(
    options: &Options,
    registry: &ToolRegistry,
    resolved_mode: permissions::PermissionMode,
    chrome_grants: &[String],
) -> Result<Permissions> {
    // Validate against the mode-independent universe of built-in tool names,
    // exactly as the skill `allowed-tools` grant path does at `:1257`
    // (`definitions_for_tools()` -- the flat 28, never the session-gated set).
    // `--allowed-tools`/`--disallowed-tools` name a tool that EXISTS, whereas
    // `--tools` narrows which ones are ACTIVE; conflating them makes a
    // legitimate `codeness -p --allowed-tools TaskCreate` abort, because the
    // session gate removes the Task quartet from the advertised pool
    // (`src/utils/tasks.ts:133-139` via `src/tools.ts:218-220`) while legacy
    // never consults a registry for these rules at all
    // (`permissionSetup.ts:895` is a pure tokenizer). Keeping the check is still
    // deliberate -- a typo must not become a silent grant -- but it must not
    // become a startup abort for a tool that is merely gated off in this mode.
    let names: HashSet<String> = registry
        .definitions
        .iter()
        .map(|item| item.name.clone())
        // Validate against the live family set, not only the startup snapshot.
        // The explicit --mcp-config loop above does not append family tools;
        // its connected resource-capable servers still make these tools real
        // (and call_family_tool already dispatches them). The same accessor
        // also covers list_changed/needs-auth transitions before permission
        // setup, without granting a tool that the registry cannot execute.
        .chain(
            registry
                .mcp
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .family_tool_definitions()
                .into_iter()
                .map(|item| item.name),
        )
        .chain(
            tools::definitions_for_tools()
                .iter()
                .map(|item| item.name.clone()),
        )
        .collect();
    let allowed_tool_rules = options.allowed_tool_rules();
    let disallowed_tool_rules = options.disallowed_tool_rules();
    for rule in allowed_tool_rules.iter().chain(&disallowed_tool_rules) {
        // The Chrome setup's grants are generated, not typed by the user, and
        // legacy never validates the array it pushes (`main.tsx:1554`). The
        // `claude-in-chrome` server can also be unreachable in this build (the
        // `--claude-in-chrome-mcp` stub), so checking them against the active
        // registry would turn a stub into a startup abort. Every user-supplied
        // rule keeps the typo check.
        if chrome_grants.iter().any(|grant| grant == rule) {
            continue;
        }
        permissions::validate_rule(rule, &names)?;
    }
    // Legacy splits three concerns that this site previously collapsed into one
    // exclusive allow-list:
    //   * `--tools` is the restrictor. Legacy passes it as `baseToolsCli` and
    //     `permissionSetup.ts:900-909` deny-expands it, which also drops those
    //     tools from the advertised set -- the net effect Rust achieves by
    //     narrowing `definitions` in `ToolRegistry::discover`. (`baseTools` is
    //     only the local name for the `--tools` option in `src/main.tsx:1101`;
    //     there is no `--base-tools` flag.)
    //   * `--allowed-tools` becomes `alwaysAllowRules` (`permissionSetup.ts:982`),
    //     which only ever pre-approves: an unlisted tool falls through to the mode
    //     baseline rather than being denied.
    //   * `--disallowed-tools` becomes `alwaysDenyRules`.
    // An exclusive allow-list applied to `--allowed-tools` has no legacy
    // counterpart, so it is routed through `with_grants` here.
    let mut deny_list = disallowed_tool_rules.clone();
    deny_list.extend(registry.base_tools_denied.iter().cloned());
    let mut policy = Permissions::with_tool_filters(None::<[&str; 0]>, deny_list);
    policy = policy.with_grants(allowed_tool_rules.clone());
    policy.register_tools(registry.definitions.iter().map(|item| item.name.clone()));
    policy = policy.with_overrides(
        registry
            .definitions
            .iter()
            .filter(|item| matches!(item.name.as_str(), "StructuredOutput" | "ToolSearch"))
            .map(|item| (item.name.clone(), Decision::Allow)),
    );
    // settings.json `permissions.allow` / `.deny` / `.ask` must be enforced, not
    // just advertised. Legacy loads every rule from disk
    // (`permissionSetup.ts:946` -> `loadAllPermissionRulesFromDisk()`,
    // `permissionsLoader.ts:120-133`) and merges it into the cliArg-seeded context
    // at `:978-991`. Until here `tool_permissions` built the policy from CLI flags
    // alone, so `"permissions": {"deny": ["Bash"]}` was inert and only
    // `--disallowed-tools` blocked anything.
    //
    // Per-source documents, not the merged value, so the
    // `allowManagedPermissionRulesOnly` short-circuit
    // (`permissionsLoader.ts:122-124`) can be honoured: when managed settings set
    // it, only the managed document's rules apply. `enabled_setting_sources()` is
    // the same helper the system prompt uses, so `--setting-sources` is respected
    // exactly like legacy's `getEnabledSettingSources()` walk.
    //
    // Deliberately NOT run through `validate_rule`: an unknown tool name in a
    // settings deny rule must stay a no-op rather than abort startup, unlike a
    // typo in `--disallowed-tools` above, which legacy treats as a hard error.
    let settings_paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let settings_enabled = config::enabled_setting_sources();
    let settings_policy = config::local_policy_sources(&settings_paths);
    let settings_sources: Vec<(permissions::PermissionRuleSource, serde_json::Value)> =
        settings_enabled
            .iter()
            .filter_map(|source| {
                config::settings_for_source(&settings_paths, *source, &settings_policy)
                    .map(|settings| (permissions::PermissionRuleSource::from(*source), settings))
            })
            .collect();
    policy = policy.with_settings_sources(settings_sources);
    // Path rules (`Read(secrets/**)`, `Edit(docs/**)`) are gitignore patterns
    // resolved against absolute roots, exactly like legacy's `patternWithRoot`
    // (`src/utils/permissions/filesystem.ts:853-917`) feeding `ignore()`
    // (`:955-1025`). `permissions.rs` cannot read cwd or home itself, so supply
    // them here. Until this call lands the matcher is inert and those rules are
    // advertised-but-unenforced; wiring it can only make a deny rule the user
    // already wrote start working, never the reverse. The child host inherits
    // this same `Permissions` by `Arc` clone (`subagent_runner.rs:319`), so
    // subagents get the same enforcement rather than a second, looser path.
    //
    // `settings_root` is legacy's `rootPathForSource` (`filesystem.ts:746-759`).
    // This port merges all settings sources in one `with_settings_sources` call,
    // so it uses one root -- cwd, which is what legacy returns for
    // cliArg/command/session/projectSettings/localSettings. Known divergence: a
    // leading-`/` rule written in USER settings resolves against cwd rather than
    // `~/.codeness` as legacy's `userSettings` branch would. Per-source roots need
    // the source carried through `with_settings_sources`, a larger change.
    //
    // The cwd here must be the SAME spelling the file tools and the attachment
    // expansion resolve against, or every relative rule silently misses:
    // `Workspace::new` canonicalizes, and on Windows `canonicalize()` returns the
    // long form of an 8.3 directory (`C:\Users\Administrator`, not the
    // `C:\Users\ADMINI~1` a raw `current_dir()` reports inside a short-named
    // tree). Legacy hits the same requirement for the same reason --
    // `bootstrap/src/state.ts:271` stores `originalCwd` as
    // `realpathSync(cwd)`, with a documented fallback to the raw cwd when
    // realpath throws (`:274`, File Provider EPERM on CloudStorage mounts). So
    // canonicalize with that same fallback rather than trusting `current_dir()`.
    let roots_cwd = legacy_resolved_cwd();
    if let Some(roots) = permissions::FilePathRoots::new(
        roots_cwd.as_deref(),
        crate::config::home_dir().as_deref(),
        roots_cwd.as_deref(),
    ) {
        policy = policy.with_file_roots(roots);
    }
    // Plan mode is a policy mode, not a blanket deny list. Its automatic denials
    // are kept apart from `--disallowed-tools`, so leaving plan mode cannot erase
    // a user rule, and ExitPlanMode/TodoWrite/AskUserQuestion stay reachable.
    // The mode is the caller's single resolution (`resolve_permission_mode`),
    // which is why this signature grew the parameter instead of re-deriving
    // `options.permission_mode`: an older version of this function bailed on
    // `Auto` here independently of `run`, so the two could report the same flag
    // at two depths. `resolved_mode` can never be `Auto` — the resolver bails
    // before returning it — so this arm cannot strand a session mid-policy.
    policy.apply_mode(resolved_mode);
    Ok(policy)
}

fn output_metadata(state: &SessionState, parent: Option<&str>) -> OutputMetadata {
    OutputMetadata {
        session_id: Some(state.runtime_id()),
        uuid: Some(api::new_uuid()),
        parent_tool_use_id: parent.map(str::to_owned),
        ..Default::default()
    }
}

/// Legacy `isImageOutput` (`src/tools/BashTool/utils.ts:49-51`):
/// `/^data:image\/[a-z0-9.+_-]+;base64,/i` on the (left-trimmed) stdout.
fn shell_stdout_is_image(stdout: &str) -> bool {
    let trimmed = stdout.trim_start();
    let Some(rest) = trimmed
        .get(..11)
        .filter(|head| head.eq_ignore_ascii_case("data:image/"))
        .map(|_| &trimmed[11..])
    else {
        return false;
    };
    let Some((media, payload)) = rest.split_once(';') else {
        return false;
    };
    !media.is_empty()
        && media
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-'))
        && payload.to_ascii_lowercase().starts_with("base64,")
}

/// Legacy `stripEmptyLines` (`src/tools/BashTool/utils.ts:22-41`): trim whole
/// empty leading/trailing lines, keeping the interior verbatim. Legacy's
/// `Out.stdout` is this view of the shell stream (`BashTool.tsx:772`), while
/// the Rust runner's `data.stdout` is the raw capture (which ends with the
/// child's newline).
fn strip_empty_lines(content: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    let Some(first) = lines.iter().position(|line| !line.trim().is_empty()) else {
        return String::new();
    };
    let last = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .unwrap_or(first);
    lines[first..=last].join("\n")
}

/// Remove Read's `N\t` numbering from the wire content, recovering the exact
/// file body legacy keeps in `toolUseResult.file.content`
/// (`FileReadTool.ts:1046-1056`). `None` when the content is not numbered (the
/// empty-slice `<system-reminder>` stub), where no file body exists.
///
/// The text arm appends `CYBER_RISK_MITIGATION_REMINDER` to the shown content
/// (legacy's mapper adds it to the tool_result block only; `data.file.content`
/// stays the raw body). Strip that suffix first, or the unnumbered reminder
/// tail makes this parse fail and drops `tool_use_result` from the user frame.
fn strip_read_line_numbers(content: &str) -> Option<String> {
    let content = content
        .strip_suffix("</system-reminder>\n")
        .and_then(|head| {
            head.rfind("\n\n<system-reminder>\n")
                .map(|index| &head[..index])
        })
        .unwrap_or(content);
    let mut lines = Vec::new();
    for line in content.split('\n') {
        let (prefix, rest) = line.split_once('\t')?;
        if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        lines.push(rest);
    }
    Some(lines.join("\n"))
}

/// The `tool_use_result` legacy attaches to a tool's user frame
/// (`src/utils/queryHelpers.ts:213-215`): the tool's structured `data` for a
/// shell call, or Read's file body, else `None` (legacy's `undefined`, omitted
/// by `JSON.stringify`).
fn tool_use_result_for(call: &ToolCall, result: &ToolResult) -> Option<serde_json::Value> {
    // Shell (`Bash`/`PowerShell`): legacy's `Out` object
    // (`BashTool.tsx:803-816`, `PowerShellTool.tsx`). The Rust `data` lays the
    // same fields out in a different order and omits `isImage`, so rebuild it
    // in legacy order and recover `isImage` from stdout.
    if let Some(data) = result.data.as_ref().and_then(serde_json::Value::as_object) {
        if data.contains_key("stdout")
            && data.contains_key("stderr")
            && data.contains_key("interrupted")
        {
            let stdout = strip_empty_lines(
                data.get("stdout")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(""),
            );
            let is_image = data
                .get("isImage")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or_else(|| shell_stdout_is_image(&stdout));
            let mut object = serde_json::Map::new();
            object.insert("stdout".to_owned(), serde_json::Value::String(stdout));
            for key in ["stderr", "interrupted"] {
                if let Some(value) = data.get(key) {
                    object.insert(key.to_owned(), value.clone());
                }
            }
            object.insert("isImage".to_owned(), serde_json::Value::Bool(is_image));
            for key in [
                "returnCodeInterpretation",
                "noOutputExpected",
                "backgroundTaskId",
                "backgroundedByUser",
                "assistantAutoBackgrounded",
                "dangerouslyDisableSandbox",
                "persistedOutputPath",
                "persistedOutputSize",
            ] {
                if let Some(value) = data.get(key) {
                    object.insert(key.to_owned(), value.clone());
                }
            }
            return Some(serde_json::Value::Object(object));
        }
        // A non-shell tool that already carries legacy's structured payload.
        return Some(serde_json::Value::Object(data.clone()));
    }
    // Read: `{type:'text', file:{filePath, content, numLines, startLine,
    // totalLines}}` (`FileReadTool.ts:1046-1056`). Only a successful,
    // numbered read has a file body.
    if tools::canonical_tool_name(&call.name) != "Read" || result.is_error {
        return None;
    }
    let file_path = call
        .input
        .get("file_path")
        .and_then(serde_json::Value::as_str)?;
    let raw = strip_read_line_numbers(&result.content)?;
    let offset = call
        .input
        .get("offset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let num_lines = raw.split('\n').count() as u64;
    // A whole-file read knows `totalLines` from the range itself. A partial
    // read re-reads the same file the tool just read; if it vanished or no
    // longer parses, the selected count is the only truthful fallback.
    let whole_file = call.input.get("offset").is_none_or(|value| value.is_null())
        && call.input.get("limit").is_none_or(|value| value.is_null());
    let total_lines = if whole_file {
        num_lines
    } else {
        std::fs::read_to_string(file_path)
            .ok()
            .map(|text| text.split('\n').count() as u64)
            .unwrap_or(num_lines)
    };
    Some(serde_json::json!({
        "type": "text",
        "file": {
            "filePath": file_path,
            "content": raw,
            "numLines": num_lines,
            "startLine": offset,
            "totalLines": total_lines,
        }
    }))
}

/// Failure of one hook-model request, mapped onto either runner's error enum.
enum HookModelFailure {
    Cancelled,
    Failed(String),
}

struct HookModelEndpoint {
    settings: Settings,
    kind: api::ProviderKind,
    native_policy: bool,
    signer: Option<Arc<dyn api::RequestSigner>>,
    config: Arc<serde_json::Value>,
}

impl HookModelEndpoint {
    fn new(parent: &ApiClient, config: &serde_json::Value) -> Arc<Self> {
        Self::capture(parent, Arc::new(config.clone()))
    }

    fn capture(parent: &ApiClient, config: Arc<serde_json::Value>) -> Arc<Self> {
        use provider_types::ProviderKind::{Anthropic, Bedrock, Vertex};
        let kind = parent.provider();
        let mut settings = parent.settings_snapshot();
        settings.provider = Some(kind);
        Arc::new(Self {
            settings,
            kind,
            config,
            signer: parent.request_signer(),
            native_policy: matches!(kind, Bedrock | Vertex)
                || (kind == Anthropic && parent.is_first_party_endpoint()),
        })
    }

    fn client(
        &self,
        explicit: Option<&str>,
        timeout: Duration,
        source: &'static str,
    ) -> Result<ApiClient> {
        let mut settings = self.settings.clone();
        let model = match explicit {
            Some(id) => id.to_owned(),
            None => model_tiers::AgentModelRoutes::from_settings(&self.config, &settings)
                .resolve_tier(model_tiers::ModelTier::Fast, &settings.model)?,
        };
        if model.is_empty() || model.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("invalid hook deployment ID");
        }
        let allowed = if self.native_policy {
            model_runtime::user_model_allowed(&model, &self.config, self.kind, &settings.config_dir)
        } else {
            model_runtime::compat_deployment_allowed(&model, &self.config)
        };
        if !allowed {
            bail!("hook model '{model}' is not allowed by the session's model policy");
        }
        if api::adapter_for(self.kind).auth_scheme() == api::AuthScheme::Signed
            && self.signer.is_none()
        {
            bail!("hook endpoint has no request signer");
        }
        settings.model = model;
        let mut client = ApiClient::new_for_provider(settings, self.kind)?;
        if let Some(signer) = &self.signer {
            client.set_request_signer(signer.clone());
        }
        Ok(client.with_timeout(timeout)?.with_query_source(source))
    }
}

/// One tool-less hook-model turn. The worker owns the client,
/// so `recv_timeout` enforces `execPromptHook.ts`'s combined signal without
/// waiting on a wedged provider; a timed-out worker is detached and bounded by
/// its own client timeout.
fn send_hook_turn(
    endpoint: Arc<HookModelEndpoint>,
    model: Option<String>,
    history: Vec<RichMessage>,
    timeout: Duration,
    query_source: &'static str,
) -> std::result::Result<String, HookModelFailure> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<String> {
            let client = endpoint.client(model.as_deref(), timeout, query_source)?;
            let options = RichOptions {
                tools: Vec::new(),
                tool_choice: None,
                reasoning_effort: None,
                // `execPromptHook.ts:76` / `execAgentHook.ts:145`: thinking
                // disabled for both hook kinds.
                thinking_mode: Some("disabled".into()),
                thinking_budget_tokens: None,
                task_budget: None,
            };
            let turn = client.send_rich(&history, &options, &api::CancellationToken::new())?;
            Ok(turn.text())
        })();
        let _ = tx.send(result);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(error)) => Err(HookModelFailure::Failed(format!("{error:#}"))),
        Err(_) => Err(HookModelFailure::Cancelled),
    }
}

fn hook_history_message(message: &serde_json::Value) -> Option<RichMessage> {
    let role = message.get("role")?.as_str()?;
    let content = message.get("content")?.as_str()?.to_owned();
    match role {
        "assistant" => Some(RichMessage {
            role: "assistant".into(),
            content: vec![api::ContentBlock::Text(content)],
            is_meta: None,
        }),
        "user" => Some(RichMessage::user(content)),
        _ => None,
    }
}

fn hook_system_message(system_prompt: String) -> RichMessage {
    RichMessage {
        role: "system".into(),
        content: vec![api::ContentBlock::Text(system_prompt)],
        is_meta: None,
    }
}

struct ApiModelHookRunner(std::sync::Mutex<Arc<HookModelEndpoint>>);

impl ToolRegistry {
    fn sync_model_hooks(&self, client: &ApiClient) {
        if let Some(runner) = &self.model_hooks {
            runner.sync_parent(client);
        }
    }
}

impl ApiModelHookRunner {
    fn install(hooks: &mut hooks::ProcessHooks, endpoint: Arc<HookModelEndpoint>) -> Arc<Self> {
        let runner = Arc::new(Self(std::sync::Mutex::new(endpoint)));
        hooks.set_prompt_hook_runner(runner.clone());
        hooks.set_agent_hook_runner(runner.clone());
        runner
    }

    fn snapshot(&self) -> Arc<HookModelEndpoint> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn replace(&self, endpoint: Arc<HookModelEndpoint>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = endpoint;
    }

    fn sync_parent(&self, client: &ApiClient) {
        self.replace(HookModelEndpoint::capture(
            client,
            self.snapshot().config.clone(),
        ));
    }
}

impl hooks::PromptHookModelRunner for ApiModelHookRunner {
    fn run_prompt_hook(
        &self,
        request: &hooks::PromptHookRequest,
    ) -> std::result::Result<String, hooks::PromptHookModelError> {
        let mut history = vec![hook_system_message(request.system_prompt.clone())];
        history.extend(request.conversation.iter().filter_map(hook_history_message));
        history.push(RichMessage::user(request.prompt.clone()));
        send_hook_turn(
            self.snapshot(),
            request.model.clone(),
            history,
            request.timeout,
            "hook_prompt",
        )
        .map_err(|failure| match failure {
            HookModelFailure::Cancelled => hooks::PromptHookModelError::Cancelled,
            HookModelFailure::Failed(error) => hooks::PromptHookModelError::Failed(error),
        })
    }
}

/// Production transport for `type: "agent"` hooks (`execAgentHook.ts`): one
/// model turn per call. The turn loop, the 50-turn ceiling and the outcome
/// mapping live in `hooks::execute_agent_hook`; a reply that does not match the
/// hook schema asks for another turn, matching the legacy loop's
/// "no structured output yet" path.
impl hooks::AgentHookModelRunner for ApiModelHookRunner {
    fn run_agent_hook_turn(
        &self,
        request: &hooks::AgentHookRequest,
    ) -> std::result::Result<hooks::AgentHookTurn, hooks::AgentHookModelError> {
        let mut history = vec![hook_system_message(request.system_prompt.clone())];
        history.push(RichMessage::user(request.prompt.clone()));
        history.extend(request.conversation.iter().filter_map(hook_history_message));
        let text = send_hook_turn(
            self.snapshot(),
            request.model.clone(),
            history,
            request.timeout,
            "hook_agent",
        )
        .map_err(|failure| match failure {
            HookModelFailure::Cancelled => hooks::AgentHookModelError::Cancelled,
            HookModelFailure::Failed(error) => hooks::AgentHookModelError::Failed(error),
        })?;
        match hooks::parse_hook_response(&text) {
            hooks::HookResponseParse::Valid(response) => {
                Ok(hooks::AgentHookTurn::Complete(response))
            }
            _ => Ok(hooks::AgentHookTurn::Continue { assistant: text }),
        }
    }
}

/// A hook batch's outcome plus the PreToolUse permission answer it carried.
///
/// `HookOutcome` keeps the input a hook rewrote but collapses the permission
/// fields away. Those are exactly what legacy hands to
/// `resolveHookPermissionDecision` (`src/services/tools/toolExecution.ts:921-929`),
/// so the PreToolUse caller needs [`hooks::HookPermissionResult`] alongside —
/// see [`permissions::resolve_hook_permission_for_call`].
struct ToolHookRun {
    outcome: HookOutcome,
    /// `None` for every run that decided nothing: no hook, a `passthrough`
    /// answer, or a batch gated off before it ran.
    permission: Option<hooks::HookPermissionResult>,
}

impl ToolHookRun {
    /// The gate's answer: nothing may run and nothing was decided.
    fn passthrough() -> Self {
        Self {
            outcome: HookOutcome::Allow,
            permission: None,
        }
    }
}

fn run_tool_hook(
    registry: &ToolRegistry,
    state: &SessionState,
    cancel: &api::CancellationToken,
    event: HookEvent,
    call: &tools::ToolCall,
    value: serde_json::Value,
    tx: &mut OutputTransaction<'_, impl io::Write>,
) -> Result<ToolHookRun> {
    // Legacy's centralized hook gate (`utils/hooks.ts:1994`, one call ahead of
    // the executor, at the top of the function every event funnels through).
    // Checked BEFORE any emit so a refused hook produces no `hook_started`
    // frame either — legacy returns before it reaches its own logging.
    if !hooks_may_run(registry.trust_gate) {
        return Ok(ToolHookRun::passthrough());
    }
    if registry.hooks.is_empty() {
        return Ok(ToolHookRun::passthrough());
    }
    let event_name = event.as_str();
    let mut emit = |subtype: &str,
                    outcome: Option<&str>,
                    detail: String,
                    stdout: String,
                    stderr: String,
                    exit_code: Option<i32>|
     -> Result<()> {
        if registry.stream
            && (registry.emit_hooks
                || matches!(
                    event,
                    hooks::HookEvent::SessionStart | hooks::HookEvent::Setup
                ))
        {
            let mut fields = serde_json::Map::new();
            fields.insert("hook_id".into(), serde_json::json!(call.id));
            fields.insert("hook_name".into(), serde_json::json!(call.name));
            fields.insert("hook_event".into(), serde_json::json!(event_name));
            if let Some(outcome) = outcome {
                // `src/cli/print.ts:655-669`: the response frame inserts
                // `output`, then `stdout`, `stderr`, and (when present)
                // `exit_code`, before `outcome`. `preserve_order` makes this
                // order the wire bytes.
                fields.insert("output".into(), serde_json::json!(detail));
                fields.insert("stdout".into(), serde_json::json!(stdout));
                fields.insert("stderr".into(), serde_json::json!(stderr));
                if let Some(exit_code) = exit_code {
                    fields.insert("exit_code".into(), serde_json::json!(exit_code));
                }
                fields.insert("outcome".into(), serde_json::json!(outcome));
            } else if subtype == "hook_progress" {
                // `src/cli/print.ts:642-653`: progress has no outcome and the
                // field order is hook_id, hook_name, hook_event, stdout,
                // stderr, output.
                fields.insert("stdout".into(), serde_json::json!(stdout));
                fields.insert("stderr".into(), serde_json::json!(stderr));
                fields.insert("output".into(), serde_json::json!(detail));
            }
            tx.emit_message(&StructuredMessage::Hook {
                subtype: subtype.into(),
                fields,
                metadata: output_metadata(state, Some(&call.id)),
            })?;
        }
        Ok(())
    };
    emit(
        "hook_started",
        None,
        String::new(),
        String::new(),
        String::new(),
        None,
    )?;
    let flag = Arc::new(AtomicBool::new(false));
    let watcher_flag = Arc::clone(&flag);
    let done = Arc::new(AtomicBool::new(false));
    let watcher_done = Arc::clone(&done);
    let token = cancel.clone();
    let monitor = thread::spawn(move || {
        while !watcher_done.load(Ordering::Acquire) {
            if token.check().is_err() {
                watcher_flag.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let mut hook_payload = hooks::payload(event, &call.name, &call.id, value);
    hook_payload["session_id"] = serde_json::Value::String(state.runtime_id());
    let progress_enabled = registry.stream
        && (registry.emit_hooks
            || matches!(
                event,
                hooks::HookEvent::SessionStart | hooks::HookEvent::Setup
            ));
    let progress_sink: Option<std::sync::Arc<std::sync::Mutex<Vec<(String, String, String)>>>> =
        progress_enabled.then(|| std::sync::Arc::new(std::sync::Mutex::new(Vec::new())));
    let result = registry.hooks.run_result_with_progress(
        event,
        &hook_payload,
        &hooks::HookContext {
            cancelled: &flag,
            timeout: Duration::ZERO,
        },
        progress_sink.clone(),
    );
    done.store(true, Ordering::Release);
    let _ = monitor.join();
    // Legacy labels the frame from the EXIT CODE, not from the decision
    // (`src/utils/hooks.ts:2606`, `:2657`, `:2680`): a blocking hook exits 2
    // and still reports `error`.
    let (outcome_label, detail, stdout, stderr, exit_code) = match &result {
        Ok(run) => {
            let label = match run.exit_code {
                Some(0) | None => "success",
                Some(_) => "error",
            };
            (
                label,
                run.raw_output
                    .clone()
                    .or_else(|| run.output.clone())
                    .unwrap_or_default(),
                run.stdout.clone().unwrap_or_default(),
                run.stderr.clone().unwrap_or_default(),
                run.exit_code,
            )
        }
        Err(error) => (
            if flag.load(Ordering::Acquire) {
                "cancelled"
            } else {
                "error"
            },
            error.to_string(),
            String::new(),
            String::new(),
            None,
        ),
    };
    let progress_frames = progress_sink
        .and_then(|sink| std::sync::Arc::try_unwrap(sink).ok())
        .map(|frames| frames.into_inner().unwrap_or_default())
        .unwrap_or_default();
    for (stdout, stderr, raw) in progress_frames {
        emit("hook_progress", None, raw, stdout, stderr, None)?;
    }
    emit(
        "hook_response",
        Some(outcome_label),
        detail,
        stdout,
        stderr,
        exit_code,
    )?;
    cancel.check()?;
    result.map(|run| ToolHookRun {
        outcome: run.to_outcome(event, &hook_payload),
        permission: run.permission_result(),
    })
}

/// The `SessionStart` startup hook, in the ONE place that builds its payload.
///
/// Extracted because `run()` now calls it from two positions — before the trust
/// dialog (a session that already has trust) and after it (a session that just
/// earned trust at the dialog, matching legacy's `main.tsx:2247` → `:2443`
/// order). Two copies of that payload would be this repo's recurring defect:
/// one decision, implemented twice, drifting.
fn run_session_start_hook(
    registry: &ToolRegistry,
    session_state: &SessionState,
    cancel: &api::CancellationToken,
) -> Result<()> {
    match run_lifecycle_hook(
        registry,
        hooks::HookEvent::SessionStart,
        serde_json::json!({
            "event": "SessionStart",
            "source": "startup",
            "session_id": session_state.runtime_id(),
        }),
        cancel,
    )? {
        HookOutcome::Block { reason } => bail!("session start hook blocked: {reason}"),
        HookOutcome::Diagnostic { message } => eprintln!("codeness: session start hook: {message}"),
        HookOutcome::Allow | HookOutcome::Modified { .. } => {}
    }
    Ok(())
}

/// The caller-supplied budget for one lifecycle hook batch, in milliseconds.
///
/// Legacy gives exactly ONE event a tighter budget than
/// `TOOL_HOOK_EXECUTION_TIMEOUT_MS`: `SessionEnd`, whose caller passes both the
/// per-hook `timeoutMs` and an `AbortSignal.timeout()` of the same value
/// (`src/utils/gracefulShutdown.ts:473-477`,
/// `src/commands/clear/conversation.ts:68-73`). Every other lifecycle event
/// therefore gets `Duration::ZERO`, which is what `hooks::effective_timeout`
/// reads as "no caller-supplied cap — use the hook's own `timeout`".
///
/// Split out from `run_lifecycle_hook` so the event→budget mapping is checkable
/// without spawning a process: the end-to-end cost of the cap is that it is
/// invisible to a unit test that only reads a constant, which is precisely how
/// the previous 1.5 s constant came to advertise parity while nothing used it.
fn lifecycle_hook_budget(event: HookEvent) -> Duration {
    if event == HookEvent::SessionEnd {
        hooks::session_end_hook_timeout()
    } else {
        Duration::ZERO
    }
}

fn run_lifecycle_hook(
    registry: &ToolRegistry,
    event: HookEvent,
    payload: serde_json::Value,
    cancel: &api::CancellationToken,
) -> Result<HookOutcome> {
    let hooks = if event == HookEvent::InstructionsLoaded {
        &registry.instruction_hooks
    } else {
        &registry.hooks
    };
    // The same centralized gate as `run_tool_hook`, placed here — before the
    // monitor thread and before `run_with_context` — because this is the
    // executor that reaches `HookEvent::SessionStart` — the only call site
    // that runs BEFORE the trust dialog. Both event collections are gated, not
    // just `hooks`: `instruction_hooks` is fed by `session_settings_hooks` too,
    // so an InstructionsLoaded
    // command from a project `.claude/settings.json` is the same class of
    // pre-trust execution.
    if !hooks_may_run(registry.trust_gate) {
        return Ok(HookOutcome::Allow);
    }
    if hooks.is_empty() {
        return Ok(HookOutcome::Allow);
    }
    // Legacy gives ONE event a tighter budget than `TOOL_HOOK_EXECUTION_TIMEOUT_MS`
    // — see `lifecycle_hook_budget`, which is where the decision lives.
    let budget = lifecycle_hook_budget(event);
    let deadline = if budget.is_zero() {
        None
    } else {
        Some(std::time::Instant::now() + budget)
    };
    let flag = Arc::new(AtomicBool::new(false));
    let watcher_flag = Arc::clone(&flag);
    let done = Arc::new(AtomicBool::new(false));
    let watcher_done = Arc::clone(&done);
    let token = cancel.clone();
    let monitor = thread::spawn(move || {
        while !watcher_done.load(Ordering::Acquire) {
            if token.check().is_err() {
                watcher_flag.store(true, Ordering::Release);
                break;
            }
            // The batch-wide half of the legacy budget. The per-hook half is the
            // `timeout` below, and `effective_timeout` takes the min; this covers
            // a batch whose hooks each finish inside the per-hook cap but whose
            // total would outrun the caller's `AbortSignal.timeout`.
            if let Some(deadline) = deadline {
                if std::time::Instant::now() >= deadline {
                    watcher_flag.store(true, Ordering::Release);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let result = hooks.run_with_context(
        event,
        &payload,
        &hooks::HookContext {
            cancelled: &flag,
            timeout: budget,
        },
    );
    done.store(true, Ordering::Release);
    let _ = monitor.join();
    cancel.check()?;
    result
}

/// Order the advertised tool set the way legacy does.
///
/// `assembleToolPool` (`src/tools.ts:345-366`) and `mergeAndFilterTools`
/// (`src/utils/toolPool.ts:55-79`) do not advertise tools in declaration
/// order: built-ins are sorted into a contiguous prefix and MCP tools are
/// sorted into a separate suffix, because the server's system-prompt cache
/// policy places a breakpoint after the last built-in -- a flat sort would
/// interleave MCP tools into the built-in prefix and invalidate downstream
/// cache keys whenever an MCP tool sorted between two built-ins.
///
/// The synthetic output tool is appended after this runs (legacy adds it
/// after all filtering), so it stays last.
fn sort_advertised_tools(definitions: &mut Vec<ToolDefinition>) {
    let is_mcp = |name: &str| {
        name.starts_with("mcp__")
            || name == mcp::LIST_MCP_RESOURCES_TOOL_NAME
            || name == mcp::READ_MCP_RESOURCE_TOOL_NAME
    };
    let mut mcp: Vec<ToolDefinition> = definitions
        .iter()
        .filter(|item| is_mcp(&item.name))
        .cloned()
        .collect();
    definitions.retain(|item| !is_mcp(&item.name));
    // Legacy sorts with `a.name.localeCompare(b.name)`. Tool names are ASCII
    // here, so an ordinal comparison orders them identically.
    definitions.sort_by(|a, b| a.name.cmp(&b.name));
    mcp.sort_by(|a, b| a.name.cmp(&b.name));
    definitions.append(&mut mcp);
}

/// The structured-output retry ceiling.
///
/// Legacy reads `MAX_STRUCTURED_OUTPUT_RETRIES` (default `5`) in
/// `QueryEngine` and stops the query once that many `StructuredOutput` calls
/// have been made, so a model that never emits schema-valid output terminates
/// instead of looping forever. A malformed or non-positive value falls back to
/// the default, matching `parseInt(...) || 5`.
fn structured_output_retry_limit() -> usize {
    std::env::var("MAX_STRUCTURED_OUTPUT_RETRIES")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(5)
}

/// The message a `--json-schema` run ends with once the synthetic tool's retry
/// budget is spent.
///
/// Legacy interpolates the ceiling into the envelope entry it reports
/// (`QueryEngine.ts:1042-1044`):
/// `Failed to provide valid structured output after ${maxRetries} attempts`.
/// The sentence deliberately carries the number and **no** `Error: ` prefix:
/// `output::FailureKind::MaxStructuredOutputRetries` reads the attempt count
/// back off this message to build `result.errors[0]`, and it prefixes the fixed
/// `-p` stdout line (`error_max_structured_output_retries` /
/// `Error: Failed to provide valid structured output after maximum retries`)
/// itself, so the two legacy string families stay distinct.
fn structured_output_retry_exhausted(attempts: usize) -> String {
    format!("Failed to provide valid structured output after {attempts} attempts")
}

/// Legacy's `isApiErrorMessage` classification of a finished provider turn.
///
/// `QueryEngine.ts:1120-1139` does **not** end an api-error run with the
/// execution-failure envelope: it yields `subtype: 'success'` with
/// `is_error: isApiError` and `result: textResult`, where `textResult` is the
/// api_error message's own text (`API Error: …`, `errors.ts:926-939`). `Some`
/// here is that text, i.e. "this turn is the api-error answer"; `None` is an
/// ordinary completed turn. A cancelled run stays a failure (`:1104-1117`).
fn api_error_answer(turn: &api::ProviderTurn) -> Option<String> {
    turn.status.failure_reason().map(api::legacy_api_error_text)
}


































































































































































































/// Legacy's `--max-budget-usd` spend ceiling (`src/QueryEngine.ts:971-1002`),
/// expressed as the message that reports it.
///
/// Returns `Some(message)` once the process's accumulated cost has REACHED the
/// cap — `>=`, legacy's own operator (`getTotalCost() >= maxBudgetUsd`), compared
/// against [`api::ProviderAccounting::total_cost_usd`], which is the port of
/// legacy's `getTotalCost()`. `None` means "no cap", legacy's
/// `maxBudgetUsd === undefined` short-circuit.
///
/// The text is load-bearing in a way a failure message normally is not:
/// `output.rs` derives the legacy `result.subtype` from the message STRING
/// (`classify_text`, which matches `Exceeded USD budget`), so this must be
/// exactly the shape `FailureKind::MaxBudgetUsd::text_line` consumes
/// (`Error: Exceeded USD budget (<amount>)`, per `src/cli/print.ts:950`) or the
/// run silently reports `error_during_execution` while still failing. `<amount>`
/// is legacy's template interpolation of the parsed option, i.e. JS `String(n)`:
/// `0.05` prints `0.05` and `5.0` prints `5`, never Rust's `5`.
/// [`chrome::js_number_to_string`] is that formatter.
fn max_budget_usd_failure(registry: &ToolRegistry) -> Option<String> {
    let budget = registry.max_budget_usd?;
    // Legacy `restoreCostStateForSession` puts the resumed totals back into
    // `STATE.totalCostUSD`, so the spend cap counts them. This port cannot
    // write the process accumulator from `main.rs`, but adding the saved total
    // here gives the same answer for the cap, which is the one decision it
    // feeds.
    let restored = registry
        .restored_cost
        .as_ref()
        .map_or(0.0, |state| state.total_cost_usd);
    max_budget_usd_for_spend(budget, api::ProviderAccounting::total_cost_usd() + restored)
}

/// The predicate and the sentence, split out so both are assertable without a
/// live accumulator or a 40-field `ToolRegistry`.
fn max_budget_usd_for_spend(budget: f64, spent: f64) -> Option<String> {
    (spent >= budget).then(|| max_budget_usd_sentence(budget))
}

/// The sentence alone, split out so the text→subtype link can be asserted
/// in-process without driving a live accumulator: `output::classify_text` is what
/// turns this string into `error_max_budget_usd`, and the two are only correct
/// together.
fn max_budget_usd_sentence(budget: f64) -> String {
    format!(
        "Error: Exceeded USD budget ({})",
        chrome::js_number_to_string(budget)
    )
}

/// Report the spend cap if it is reached. The one loop-top call site; the three
/// terminal branches call [`max_budget_usd_failure`] directly because they bail
/// inline rather than via `?`.
fn check_max_budget_usd(registry: &ToolRegistry) -> Result<()> {
    if let Some(message) = max_budget_usd_failure(registry) {
        bail!("{message}");
    }
    Ok(())
}

































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































/// Shared bounded JSONL projection; callers keep their existing prefix/range.
fn rich_conversation_transcript(messages: &[RichMessage]) -> Result<String> {
    Ok(compact::project_rich_compact_transcript(messages)?.text)
}

/// Replace only the non-system prefix, after a summary succeeds. The callback
/// keeps range selection, typed-message retention and boundary mapping testable
/// without a provider request.
fn compact_in_memory_prefix(
    conversation: &mut Vec<RichMessage>,
    prior_history_len: &mut usize,
    summarize: impl FnOnce(&[RichMessage]) -> Result<String>,
) -> Result<bool> {
    let system_count = conversation
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    let Some(prefix_end) = compact::rich_compact_prefix_end(conversation) else {
        return Ok(false);
    };
    if prefix_end <= system_count {
        return Ok(false);
    }
    let summary = summarize(&conversation[system_count..prefix_end])?;
    let mut summary_msg = RichMessage::user(session::compact_user_summary_message(
        &summary, true, None, false,
    ));
    summary_msg.content.extend(instruction_context::compaction_attachments(
        &conversation[system_count..prefix_end],
        &conversation[prefix_end..],
    ));
    // This is a boundary, not a message index: keep boundaries before/at the
    // replacement start; map interior boundaries to the summary's end; shift
    // later boundaries by the number removed minus one. Clamp to the original
    // length so failed-turn recovery can safely slice at the mapped boundary.
    let prior = (*prior_history_len).min(conversation.len());
    let updated_prior = if prior <= system_count {
        prior
    } else {
        system_count + 1 + prior.saturating_sub(prefix_end)
    };
    conversation.splice(system_count..prefix_end, std::iter::once(summary_msg));
    *prior_history_len = updated_prior;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn try_auto_compact_in_turn(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    registry: &mut ToolRegistry,
    conversation: &mut Vec<RichMessage>,
    prior_history_len: &mut usize,
    pre_tokens: u64,
    cancel: &api::CancellationToken,
) -> Result<bool> {
    if let Some(original) = state.session.as_ref().cloned() {
        if let Ok(prefix_count) = original
            .compact_prefix_count()
            .or_else(|_| original.compact_prefix_for_api_rounds())
        {
            let system_count = original
                .messages
                .iter()
                .take_while(|message| message.role == "system")
                .count();
            match run_lifecycle_hook(
                registry,
                HookEvent::PreCompact,
                serde_json::json!({
                    "event": "PreCompact",
                    "trigger": "auto",
                    "session_id": original.id,
                    "messages_to_summarize": prefix_count - system_count,
                }),
                cancel,
            )? {
                HookOutcome::Block { .. } => return Ok(false),
                HookOutcome::Diagnostic { message } => {
                    eprintln!("codeness: pre-compact hook: {message}");
                }
                HookOutcome::Allow | HookOutcome::Modified { .. } => {}
            }
            let transcript = compact_transcript(&original, prefix_count)?;
            let summary = request_compact_summary(client, &transcript, "", cancel)?;
            let transcript_path = session_transcript_path(state, &original.id);
            let mut compacted = original.clone();
            compacted.compact_with_boundary(
                prefix_count,
                &summary,
                session::CompactTrigger::Auto,
                pre_tokens,
                true,
                transcript_path.as_deref(),
                false,
                None,
                tool_discovery::session_discovered(&original)
                    .into_iter()
                    .collect(),
            )?;
            let updated_history = compacted.replay_history_for_provider(client.api_format())?;
            let current_user = messages.last().cloned();
            let mut updated_messages = compacted.messages.clone();
            if let Some(user_msg) = current_user {
                updated_messages.push(user_msg);
            }
            state.session = Some(compacted);
            if let Err(error) = state.save() {
                state.session = Some(original);
                return Err(error);
            }
            *messages = updated_messages;
            let replace_end = (*prior_history_len).min(conversation.len());
            conversation.splice(0..replace_end, updated_history.iter().cloned());
            *prior_history_len = updated_history.len();
            registry.history = updated_history;
            let _ = run_lifecycle_hook(
                registry,
                HookEvent::PostCompact,
                serde_json::json!({
                    "event": "PostCompact",
                    "trigger": "auto",
                    "session_id": state.runtime_id(),
                    "messages_summarized": prefix_count - system_count,
                }),
                cancel,
            );
            return Ok(true);
        }
    }
    compact_in_memory_prefix(conversation, prior_history_len, |prefix| {
        let transcript = rich_conversation_transcript(prefix)?;
        request_compact_summary(client, &transcript, "", cancel)
    })
}

























































































































































































































































































/// The [`attachments::PromptTurnState`] for the one producer this call site can
/// actually feed: `budget_usd`, which legacy reads off
/// `toolUseContext.options.maxBudgetUsd` (`src/utils/attachments.ts:975`, the
/// producer at `:3844-3858`).
///
/// Built from `default()` and then only these two fields, so every other
/// producer in the family keeps exactly the answer it gave under the
/// four-argument `inject_prompt_attachments` (which passes `default()`):
///
///   * `max_budget_usd` — the flag's value. `None` ⇒ the producer returns an
///     empty vec, so a run without `--max-budget-usd` emits nothing new. Legacy's
///     `undefined` check (`:3845`) is the same arm.
///   * `used_cost_usd` — `getTotalCostUSD()` (`:3849`), whose port is
///     `api::ProviderAccounting::total_cost_usd()`, the very accumulator the
///     stop-check at [`max_budget_usd_failure`] compares against. Using anything
///     else would tell the model a spend the run's own cap does not see.
///
/// NOT supplied, deliberately: `agent_id` (so `is_main_thread` is true, which is
/// legacy's answer here — `:770` `isMainThread = !toolUseContext.agentId`, and
/// `ask_rich` is the MAIN loop; the subagent runner is a separate path), and the
/// rest of the reminder family, which needs session state this function does not
/// own. Wiring those is the `_with_state` entry point's job and would change
/// bytes on surfaces this task is not about.
///
/// Neither diagnostic label is switched on here either: `bash_tool_available`
/// and `diagnostics_sink` stay at their `default()` values because this helper
/// has no view of the advertised tool pool or of the LSP registry. The turn loop
/// fills both in through [`ToolRegistry::attachment_turn_state`], which is where
/// the real answers live.
fn budget_attachment_state(
    max_budget_usd: Option<f64>,
    used_cost_usd: f64,
) -> attachments::PromptTurnState<'static> {
    let mut state = attachments::PromptTurnState::default();
    state.max_budget_usd = max_budget_usd;
    state.used_cost_usd = used_cost_usd;
    state
}

/// `getSettings_DEPRECATED()?.outputStyle` (`attachments.ts:1595-1601`), lifted
/// out of a merged settings document.
///
/// Split out as a pure function so the wiring is assertable without a settings
/// chain on disk: `ask_rich` needs a live provider client, and this takes
/// exactly the one input the producer reads.
///
/// Two details are legacy's, not conveniences:
///
///   * a non-string value is `None`, not a stringified one. `outputStyle` is a
///     plain `z.string()` (`settings/types.ts:673-676`), so a number or object
///     can only arrive from a document that failed validation — and
///     `load_settings_with_errors` has already dropped such a document whole.
///   * `""` is KEPT. Legacy's `settings?.outputStyle || 'default'` folds it, and
///     so does [`attachments::get_output_style_attachment`]'s
///     `.filter(|s| !s.is_empty())`; folding it here too would hide the
///     difference between an unset key and an empty one for no gain.
fn output_style_setting(merged: &serde_json::Value) -> Option<String> {
    merged
        .get("outputStyle")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn session_thinking(options: &Options) -> Result<(Option<String>, Option<u64>)> {
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let settings = config::load_settings_with_errors(
        &paths,
        &config::enabled_setting_sources(),
        &config::local_policy_sources(&paths),
        plugins::plugin_settings_base().as_ref(),
    );
    Ok(session_thinking_with_settings(options, &settings.settings))
}

fn session_thinking_with_settings(
    options: &Options,
    settings: &serde_json::Value,
) -> (Option<String>, Option<u64>) {
    let (mode, budget) = thinking_from_sources(
        options.thinking.as_deref(),
        std::env::var("MAX_THINKING_TOKENS").ok().as_deref(),
        options.max_thinking_tokens,
        settings
            .get("alwaysThinkingEnabled")
            .and_then(serde_json::Value::as_bool),
    );
    (Some(mode), budget)
}

fn thinking_from_sources(
    explicit: Option<&str>,
    env_budget: Option<&str>,
    cli_budget: Option<f64>,
    enabled: Option<bool>,
) -> (String, Option<u64>) {
    // An explicit CLI budget outranks the env budget — the same fallback-only
    // contract the provider layer already applies to `MAX_THINKING_TOKENS`
    // (`explicit_budget_outranks_zero_max_thinking_env_on_every_provider`).
    // The env's ≤0/garbage "disable thinking" shortcut only fires when no
    // CLI budget was given; previously `MAX_THINKING_TOKENS=0
    // --max-thinking-tokens 8192` silently disabled thinking outright.
    let tokens = match cli_budget {
        Some(value) => Some(value),
        None => match env_budget.filter(|raw| !raw.is_empty()) {
            Some(raw) => {
                let parsed = crate::compact::js_parse_int_radix10(raw);
                if explicit.is_none() && parsed.is_none_or(|value| value <= 0) {
                    return ("disabled".into(), None);
                }
                parsed.map(|value| value as f64)
            }
            None => None,
        },
    };
    resolve_session_thinking(explicit, tokens, enabled).unwrap_or_else(|| ("adaptive".into(), None))
}

fn resolve_session_thinking(
    explicit: Option<&str>,
    max_thinking_tokens: Option<f64>,
    always_thinking_enabled: Option<bool>,
) -> Option<(String, Option<u64>)> {
    match explicit {
        Some("disabled") => return Some(("disabled".into(), None)),
        Some("enabled" | "adaptive") => {
            return Some((
                "adaptive".into(),
                max_thinking_tokens
                    .filter(|tokens| *tokens > 0.0)
                    .map(|v| v as u64),
            ));
        }
        Some(_) => return Some(("disabled".into(), None)),
        None => {}
    }
    if let Some(tokens) = max_thinking_tokens {
        if tokens > 0.0 {
            return Some(("enabled".into(), Some(tokens as u64)));
        }
        if tokens == 0.0 {
            return Some(("disabled".into(), None));
        }
    }
    Some((
        if always_thinking_enabled == Some(false) {
            "disabled".into()
        } else {
            "adaptive".into()
        },
        None,
    ))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn resolve_session_thinking_mode(
    explicit: Option<&str>,
    max_thinking_tokens: Option<&str>,
    always_thinking_enabled: Option<bool>,
) -> Option<String> {
    Some(thinking_from_sources(explicit, max_thinking_tokens, None, always_thinking_enabled).0)
}

/// `getLocalISODate()` (`src/constants/common.ts:4-15`) — the LIVE clock, as
/// opposed to [`prompt_environment::get_session_start_date`], which memoizes the
/// first answer for the rest of the process.
///
/// The distinction is load-bearing here, not stylistic. `get_date_change_attachments`
/// exists precisely to notice that the local date moved while the session was
/// open; handing it the memoized session-start date would make it compare a value
/// with itself forever, and the `date_change` label could never fire. Legacy makes
/// the same split: the prompt's `Date:` line uses `getSessionStartDate`
/// (`common.ts:17-24`, memoized for prompt-cache stability) while the attachment
/// calls `getLocalISODate` on every turn (`attachments.ts:1414`).
///
/// `CLAUDE_CODE_OVERRIDE_DATE` is honoured first and is re-read each call, since
/// that is what legacy's `if (process.env.CLAUDE_CODE_OVERRIDE_DATE)` does — a JS
/// empty string is falsy, so an empty override falls through to the real date,
/// which is why the filter is in `prompt_environment::local_iso_date`.
fn get_local_iso_date() -> String {
    prompt_environment::local_iso_date(
        std::env::var("CLAUDE_CODE_OVERRIDE_DATE").ok().as_deref(),
        chrono::Local::now().date_naive(),
    )
}

/// The `ReminderEnv` the two reminder getters read (`attachments.ts:3264-3315`,
/// `:3373-3430`), built from the facts this build actually has.
///
/// Pure, so both branches of `todo_v2_enabled` are assertable without a live
/// process: that field is legacy's own `isTodoV2Enabled()`, and the producers
/// select between `todo_reminder` and `task_reminder` on it
/// (`attachments.rs:6544-6560`), so a hardcoded value here would silently delete
/// one of the two labels.
///
/// Every input is legacy's, not a guess:
///
///   * `has_todo_write` / `has_task_update` — `toolUseContext.options.tools.some(
///     t => toolMatchesName(t, …))`, the tools THIS REQUEST advertises. The
///     caller assembles the list through `tool_discovery::request_tools`, so
///     deferred tools hidden behind `ToolSearch` and `--tools` removals are
///     already reflected.
///   * `has_brief_tool` — `BRIEF_TOOL_NAME && tools.some(...)`. `SendUserMessage`
///     does not exist in this build at all (`tools/mod.rs` advertises no such
///     definition; legacy gates it on `feature('KAIROS') ||
///     feature('KAIROS_BRIEF')`, `BriefTool.ts:131`), so this is `false` because
///     the tool is genuinely absent, not because the field was skipped.
///   * `todo_v2_enabled` — [`tools::todo_v2_enabled_for_session`], which is
///     `CLAUDE_CODE_ENABLE_TASKS` OR interactive. Passed in as a value so a test
///     can drive it both ways, the precedent `PromptAttachmentEnv::todo_v2_enabled`
///     already set.
///   * `user_type_is_ant` — `api::user_type_is_ant()`, the same live read the
///     retry policy uses.
fn reminder_env(
    advertised: &[String],
    todo_v2_enabled: bool,
    user_type_is_ant: bool,
) -> attachments::ReminderEnv {
    let advertised = |name: &str| advertised.iter().any(|item| item == name);
    attachments::ReminderEnv {
        has_todo_write: advertised(attachments::TODO_WRITE_TOOL_NAME),
        has_task_update: advertised(attachments::TASK_UPDATE_TOOL_NAME),
        // See above: the tool has no definition in this build.
        has_brief_tool: false,
        todo_v2_enabled,
        user_type_is_ant,
    }
}

/// `appState.todos[agentId ?? sessionId] ?? []` (`attachments.ts:3302-3304`) as
/// the JSON the renderer reads.
///
/// The state field is `Option<&Value>` and the registry holds `&[TodoItem]`, so a
/// serialization step IS required — this is it, and it is the whole reason the
/// field's type was not simply reused.
///
/// The shape is [`TodoItem::to_json`]'s, which is the same object the `TodoWrite`
/// tool result carries: `content`, `status` (legacy's lowercase spelling), and
/// `activeForm`. The renderer reads exactly `status` and `content`
/// (`attachments.rs:8077-8080`), but all three are emitted because an empty list
/// and a populated one must serialize the same way legacy's `appState` did.
///
/// An EMPTY list is `[]`, not `None`: legacy normalises an absent key to an empty
/// array (`?? []`) and `get_todo_reminder_attachments` counts it as zero items
/// rather than skipping the label, so folding the two together here would be
/// wrong in the one case that matters (a reminder with no todos yet).
fn todos_as_json(todos: &[tools::TodoItem]) -> serde_json::Value {
    serde_json::Value::Array(
        todos
            .iter()
            .map(|todo| {
                serde_json::json!({
                    "content": todo.content,
                    "status": todo.status.as_str(),
                    "activeForm": todo.active_form,
                })
            })
            .collect(),
    )
}

/// `listTasks(getTaskListId())` (`attachments.ts:3419`) as the `Vec<Value>` the
/// `task_reminder` producer and renderer take.
///
/// The task schema is `TaskSchema` (`src/utils/tasks.ts:76-89`), whose keys are
/// camelCase and whose `id` is part of the record — the renderer prints
/// `#${task.id}. [${task.status}] ${task.subject}` (`messages.ts:3690`), so a
/// serialization that dropped the id would render `#undefined.` for every row.
///
/// `blocks`/`blockedBy`/`metadata` are carried because the schema has them, and
/// `activeForm`/`owner` only when present — the same presence rule
/// `TaskStore::write_task` applies to the on-disk file, so the value in the
/// prompt matches the value on disk.
///
/// A file that fails `get`'s schema check is skipped by [`tools::TaskStore::list`]
/// already, which is legacy's `results.filter((t): t is Task => t !== null)`.
fn tasks_as_json(tasks: &[(String, tools::TaskData)]) -> Vec<serde_json::Value> {
    tasks
        .iter()
        .map(|(id, task)| {
            let mut object = serde_json::Map::new();
            object.insert("id".into(), serde_json::json!(id));
            object.insert("subject".into(), serde_json::json!(task.subject));
            object.insert("description".into(), serde_json::json!(task.description));
            if let Some(active_form) = &task.active_form {
                object.insert("activeForm".into(), serde_json::json!(active_form));
            }
            if let Some(owner) = &task.owner {
                object.insert("owner".into(), serde_json::json!(owner));
            }
            object.insert("status".into(), serde_json::json!(task.status.as_str()));
            object.insert("blocks".into(), serde_json::json!(task.blocks));
            object.insert("blockedBy".into(), serde_json::json!(task.blocked_by));
            if let Some(metadata) = &task.metadata {
                object.insert(
                    "metadata".into(),
                    serde_json::Value::Object(metadata.clone()),
                );
            }
            serde_json::Value::Object(object)
        })
        .collect()
}

/// `getTokenUsageAttachment` (`attachments.ts:3805-3822`) with the effective
/// window and the model resolved the way legacy resolves them.
///
/// `CLAUDE_CODE_ENABLE_TOKEN_USAGE_ATTACHMENT` is the whole gate (`:3809`), so a
/// run that never set it emits nothing — which is every run by default, and the
/// reason leaving this field unwired was invisible.
///
/// `total` is `getEffectiveContextWindowSize(model)` (`autoCompact.ts:33-50`):
/// the model window capped by `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, minus
/// `min(maxOutputTokens, MAX_OUTPUT_TOKENS_FOR_SUMMARY)` — NOT the raw window the
/// `compaction_reminder` producer tests against, which is why that producer takes
/// two separate window fields.
fn effective_window_for_model(model: &str) -> u64 {
    let context_window = compact::model_context_window(model);
    let max_output_tokens = compact::model_max_output_tokens(model);
    let window_override = std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|raw| compact::js_parse_int_radix10(&raw));
    compact::effective_context_window_size(context_window, max_output_tokens, window_override)
        .max(0) as u64
}

/// `getTokenCountFromUsage` (`tokens.ts:46-53`): `input + cache_creation +
/// cache_read + output`.
///
/// The Rust port keeps only the input half as
/// [`ToolRegistry::last_input_tokens`], which is why the whole usage object is
/// stored alongside it. Passing the input half alone would understate the figure
/// by the entire cache read on a long session — the part of the context the model
/// is actually looking at — and legacy adds it explicitly.
///
/// Both cache spellings are read because the wire families disagree:
/// `cache_read_input_tokens` is Anthropic's and `cached_tokens` is what the
/// OpenAI-compatible flatteners emit, the same pair `ProviderAccounting::record`
/// folds. A missing field is `0`, matching legacy's `?? 0`.
/// The `ModeState` `ask_rich` hands the attachment producers, built from the live
/// `PlanModeState` the registry carries.
///
/// Split out as a pure function so the wiring can be ASSERTED: `ask_rich` needs a
/// live provider client, and this takes exactly the two inputs it reads.
///
/// Why it matters: `PromptTurnState::default()` documents that "every producer
/// contributes nothing", and `turn_state.mode` stayed `None`, so
/// `get_plan_mode_attachments` returned on its first line (`if state.mode !=
/// "plan"`) regardless of the session's mode. The plan-mode family — and the
/// `auto_mode` sibling sharing this gate — were unreachable.
fn plan_mode_render_state(
    mode: permissions::PermissionMode,
    has_exited_plan_mode: bool,
) -> attachments::ModeState {
    attachments::ModeState {
        // `as_str()` is legacy's own lowercase spelling; the producer compares
        // against the literal "plan".
        mode: mode.as_str().to_owned(),
        has_exited_plan_mode,
        // One-shot consume flags. They leave through `TurnStateUpdates`, so a fresh
        // turn starts them false — legacy resets the same two.
        needs_plan_mode_exit: false,
        needs_auto_mode_exit: false,
        auto_mode_active: false,
    }
}

/// The payload a streaming-executor worker hands back to the thread that owns
/// the registry.
///
/// A concurrency-safe call runs on a [`LocalTools`] fork: the fork records the
/// read snapshots and `isMeta` notes the call produced, and neither may be
/// adopted by the parent until the result is actually yielded (the executor can
/// hand results back out of completion order within a safe group). Folding the
/// fork in at yield time preserves that, and keeps a discarded batch from
/// touching the parent at all.
/// Legacy's `saveWorktreeState(getCurrentWorktreeSession())` re-persist
/// (`clear/conversation.ts:239-241`, `REPL.tsx:1918-1923`): the new lineage
/// keeps the live record, re-serialized through the stripped shape. With no
/// live record legacy writes nothing at all (`if (worktreeSession)`), so the
/// target's `worktree_state` stays *absent* — clearing only the inherited name.
/// Writing `Some(null)` here would claim an explicit exit that never happened.
fn carry_worktree_state(from: &crate::session::Session, to: &mut crate::session::Session) {
    match crate::session::PersistedWorktreeSession::from_transcript_value(
        from.metadata.worktree_state.as_ref(),
    ) {
        Some(record) => to.record_worktree_state(Some(record)),
        None => to.metadata.worktree = None,
    }
}

/// Apply the worktree record a tool call wrote to the session, eagerly, the way
/// legacy's in-tool `saveWorktreeState` does (`EnterWorktreeTool.ts:97`,
/// `ExitWorktreeTool.ts:142`).
///
/// Only the metadata moves here. `metadata.cwd` is the caller's decision
/// (`Session::record_worktree_state`): a mid-session `EnterWorktree` does not
/// move the process cwd, and legacy keeps `projectRoot` on the original
/// directory for exactly this path.
fn apply_worktree_change(state: &mut SessionState, change: tools::WorktreeStateChange) {
    let Some(session) = state.session.as_mut() else {
        return;
    };
    match change {
        tools::WorktreeStateChange::Entered(record) => {
            let session_id = session.id.clone();
            session.record_worktree_state(Some(record.to_persisted(&session_id)));
        }
        tools::WorktreeStateChange::Exited { original_cwd } => {
            session.record_worktree_state(None);
            // Legacy's `restoreSessionToOriginalCwd` (`ExitWorktreeTool.ts:136`)
            // does `setCwd(originalCwd)`; Rust's process cwd already is that
            // directory, so this keeps the field truthful if it ever was not.
            session.metadata.cwd = Some(original_cwd);
        }
    }
    if let Err(error) = state.save() {
        // Legacy's write is synchronous inside the tool; Rust must not fail a
        // turn whose tool already ran, so this reports like
        // `record_content_replacements` does.
        eprintln!("codeness: could not record worktree state: {error}");
    }
}

struct ToolWorkerAttachment {
    fork: Option<LocalTools>,
    meta_notes: Vec<Vec<api::ContentBlock>>,
    worktree_change: Option<tools::WorktreeStateChange>,
    created_file: Option<tty::CreatedFilePreview>,
}

/// Report exactly one completion for a worker, even if its body panics.
///
/// The executor waits on its completion channel, so a panicking worker that
/// never reported would leave a call `Executing` forever. Dropping this guard
/// on the unwind path sends a failure result instead, which is what the model
/// would need to see if a tool implementation panicked.
struct WorkerReport {
    sender: std::sync::mpsc::Sender<streaming_tool_executor::Completion<ToolWorkerAttachment>>,
    id: String,
    sent: bool,
}

impl WorkerReport {
    fn new(
        sender: std::sync::mpsc::Sender<streaming_tool_executor::Completion<ToolWorkerAttachment>>,
        id: String,
    ) -> Self {
        Self {
            sender,
            id,
            sent: false,
        }
    }

    fn send(&mut self, completion: streaming_tool_executor::Completion<ToolWorkerAttachment>) {
        self.sent = true;
        let _ = self.sender.send(completion);
    }
}

impl Drop for WorkerReport {
    fn drop(&mut self) {
        if !self.sent {
            let _ = self.sender.send(streaming_tool_executor::Completion::new(
                &self.id,
                ToolResult::failure(&self.id, "tool execution worker panicked"),
            ));
        }
    }
}

/// Legacy `tool.requiresUserInteraction?.()` at the PreToolUse composition
/// (`src/services/tools/toolHooks.ts:344`). Only two built-ins implement it —
/// `AskUserQuestionTool.requiresUserInteraction()` (`AskUserQuestionTool.tsx:155`)
/// and `ExitPlanModeV2Tool.requiresUserInteraction()` (`ExitPlanModeV2Tool.ts:185`)
/// — so for those a hook `allow` alone does not satisfy the call: the hook must
/// also supply `updatedInput` (`toolHooks.ts:352-357`).
fn tool_requires_interaction(tool_name: &str) -> bool {
    matches!(tool_name, "AskUserQuestion" | "ExitPlanMode")
}

fn permission_denial_for_status(
    call: &tools::ToolCall,
    status: tool_loop::DispatchStatus,
) -> Option<output::PermissionDenial> {
    matches!(
        status,
        tool_loop::DispatchStatus::Denied | tool_loop::DispatchStatus::NeedsApproval
    )
    .then(|| output::PermissionDenial {
        tool_name: output::sdk_compat_tool_name(&call.name).to_owned(),
        tool_use_id: call.id.clone(),
        tool_input: call.input.clone(),
    })
}

























/// Execute one streaming-executor start: pre-hook, permission gate, then either a
/// worker on a `LocalTools` fork (concurrency-safe + `Allow`) or the inline
/// dispatcher. Shared by the post-turn driver and the mid-stream pump so the
/// two paths cannot drift.
fn run_executor_start<W: io::Write>(
    client: &ApiClient,
    start: streaming_tool_executor::ToolStart,
    registry: &mut ToolRegistry,
    state: &SessionState,
    permissions: &Permissions,
    cancel: &api::CancellationToken,
    sdk_permission: Option<&print_io::SharedSdkRemoteIo>,
    tx: &mut OutputTransaction<'_, W>,
    executor: &mut streaming_tool_executor::StreamingToolExecutor<ToolWorkerAttachment>,
) -> Result<()> {
    let call = &start.call;
    let name = tools::canonical_tool_name(&call.name);
    if name == tools::TEAM_CREATE_TOOL_NAME {
        registry.local.set_team_lead_model(client.model());
    } else if matches!(name, "Agent" | "SendMessage") {
        let mut child_options = RichOptions {
            reasoning_effort: registry.effort.clone(),
            thinking_mode: registry.thinking_mode.clone(),
            thinking_budget_tokens: registry.thinking_budget_tokens,
            ..RichOptions::default()
        };
        if let Some(live) = &registry.live_controls {
            live.effort.apply_to_new_child(&mut child_options);
        }
        registry
            .local
            .set_subagent_parent_turn(client.model(), &child_options);
    }
    if let Some(control) = &registry.live_controls {
        registry.local.plan_state_mut().set_mode(control.mode());
    }
    let mut actual = call.clone();
    // Ctrl+O transcript row for this call, drawn when it starts --
    // legacy draws the bullet immediately, and the row turns red later
    // if the result says `is_error` (pairing is by `tool_use_id` inside
    // `tty::record_transcript`, mirroring legacy's `erroredToolUseIDs`
    // lookup, so no re-emit is needed here). Recorded from `call`, not
    // `actual`: the hook-modified input is what ran, but the row shows
    // what the model asked for.
    tty::record_transcript(
        tty::TranscriptEntry::tool_call(&call.name, &call.input).with_id(&call.id),
    );
    let _ = tools::destructive_warning_for_call(&call.name, &call.input);
    // Long-running shell commands report through the executor's progress
    // seam: the shell poll loop ticks the reporter while the child is alive,
    // and the shared 30 s throttle decides which ticks become frames. Only the
    // shells tick, so legacy's Read still emits no `tool_progress`.
    let reporter = (registry.stream && matches!(call.name.as_str(), "Bash" | "PowerShell"))
        .then(|| executor.progress_reporter(&call.id, &call.name));
    // Legacy runs PreToolUse hooks before the permission gate: a hook
    // may rewrite an input that would otherwise be denied (and the
    // rewritten call is then judged by the normal policy). Skipping
    // the hook for a non-Allow initial decision loses that contract;
    // the black-box hook fixture relies on exactly this ordering.
    let pre = run_tool_hook(
        registry,
        state,
        cancel,
        HookEvent::PreToolUse,
        call,
        call.input.clone(),
        tx,
    );
    // A skill's `allowed-tools` is a grant, so it is unioned into the
    // policy used for this turn's calls (`with_grants` never denies),
    // matching legacy `alwaysAllowRules.command`. The previous
    // revision built a second *exclusive* policy from the same rules
    // and denied anything outside it, which is why `/skill` with
    // `allowed-tools: Read` could not also call Write -- legacy keeps
    // every enabled tool advertised and merely pre-approves Read.
    // Everything the human can grant mid-session is folded over the
    // CLI policy before the call is judged, so a "don't ask again"
    // from an earlier answer pre-approves the next one (legacy's
    // `alwaysAllowRules` + session `setMode`, applied per decision).
    // Clone the two pieces the approver needs BEFORE the closure so
    // the executor keeps the only mutable borrow of `registry`.
    // The dialog is offered ONLY when a prompt can actually be
    // shown. Legacy auto-rejects (`AUTO_REJECT_MESSAGE`,
    // `permissions.ts:932-951`) only when
    // `shouldAvoidPermissionPrompts` is set, and that flag is set
    // only by forked/async subagents (`forkedAgent.ts:371`,
    // `runAgent.ts:449`) — never by a plain `-p` run, which gets the
    // plain `NeedsApproval` ask text instead. Routing a no-TTY run
    // through the approver would have produced the auto-reject bytes
    // for every headless call; `tests/cli_fixture.rs::
    // denied_write_does_not_touch_workspace_and_reports_result` is
    // the black-box pin for that distinction.
    let can_prompt = tty::interactive_terminal_available();
    let approvals = registry.approvals.clone();
    let live_for_approval = registry.live_controls.clone();
    let roots: Vec<std::path::PathBuf> = registry.local.workspace().roots().to_vec();
    // `--permission-prompt-tool` (`print.ts:4294-4324`): the name is
    // resolved once per turn on the first would-ask call and cached
    // for the rest of it, exactly like legacy's `resolved`. Cloned out
    // of the registry before `scoped` takes its exclusive borrow,
    // because the router needs the same `Arc<Mutex<McpRegistry>>`.
    let prompt_tool = registry
        .permission_prompt_tool
        .clone()
        .filter(|name| name != "stdio" && !name.is_empty());
    let sdk_url = registry.sdk_url;
    let sdk_permission = sdk_permission.cloned();
    let prompt_mcp = registry.mcp.clone();
    let resolved_prompt_tool: Option<String> = None;
    let resolved_prompt_tool = std::cell::RefCell::new(resolved_prompt_tool);
    let pending_denial = std::cell::RefCell::new(None);
    let pending_denial_ref = &pending_denial;
    let scoped = move |call: &tools::ToolCall,
                       registry: &mut ToolRegistry,
                       progress: &mut dyn FnMut(),
                       decision: permissions::PermissionDecision| {
        let snapshot = approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let policy = registry.live_call_policy(permissions, &snapshot);
        // `--sdk-url` forces the `'stdio'` strategy
        // (`src/cli/print.ts:802-805`): a would-ask call is answered by the
        // SDK host over the same socket that carries the turn frames. The
        // lock is taken only for the control-request round-trip; the tool
        // itself runs after it is released, so the output sink can write the
        // result.
        if sdk_url {
            if let Some(sdk_permission) = sdk_permission.as_ref() {
                let (_, ask_details) = policy.decide_call_detailed(call, &PermissionContext::default());
                let dispatched = tool_loop::dispatch_call_via_sdk_permission(
                    call,
                    decision,
                    ask_details.as_ref(),
                    |request, request_id| {
                        let mut remote = sdk_permission
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let answer = remote.request_can_use_tool(request, request_id);
                        // The wait can only read one frame at a time, so every
                        // `control_request` the host sent while the permission
                        // prompt was pending sits in `deferred`. Answer each one
                        // now, in arrival order; an `interrupt`/`end_session`
                        // aborts the turn exactly like legacy's
                        // `abortController.abort()` (`print.ts:2831-2862`).
                        match remote.drain_deferred_control_requests() {
                            Ok(true) => cancel.cancel(),
                            Ok(false) => {}
                            Err(error) => {
                                return Err(crate::structured_io::RequestFailure::Protocol(
                                    error.to_string(),
                                ));
                            }
                        }
                        answer
                    },
                    || cancel.is_cancelled(),
                    || cancel.cancel(),
                    |call| registry.execute_with_progress(call, cancel, Some(&mut *progress)),
                );
                if let Err(error) =
                    registry.apply_host_permission_updates(&dispatched.permission_updates)
                {
                    eprintln!("codeness: could not apply host permission updates: {error:#}");
                }
                *pending_denial_ref.borrow_mut() =
                    permission_denial_for_status(call, dispatched.status);
                return dispatched.result;
            }
            // Without the shared handle the round-trip cannot be attempted;
            // refuse by name rather than falling through to the no-terminal
            // path the SDK host would never see.
            if decision.outcome() == permissions::PermissionOutcome::NeedsApproval
            {
                *pending_denial_ref.borrow_mut() = permission_denial_for_status(
                    call,
                    tool_loop::DispatchStatus::NeedsApproval,
                );
                return ToolResult::failure(call.id.clone(), SDK_STDIO_PERMISSION_REFUSAL);
            }
        }
        // `--permission-prompt-tool` comes FIRST, ahead of the
        // terminal check, because in legacy the MCP tool REPLACES the
        // human prompt rather than feeding it: `getCanUseToolFn`
        // installs `createCanUseToolWithPermissionPrompt` whenever the
        // option is set, and it never consults
        // `shouldAvoidPermissionPrompts` or whether a terminal exists
        // (`src/cli/print.ts:4267-4278`, `:4149-4263`). The flag is
        // documented for `--print`, which is exactly the no-terminal
        // case — placing this after `!can_prompt` made the flag a
        // no-op in the only mode it is meant for. Measured by lane
        // r100-promptverify through the real binary behind a ConPTY.
        if let Some(prompt_tool) = prompt_tool.as_deref() {
            let prompt_mcp = prompt_mcp.clone();
            let dispatched = tool_loop::dispatch_call_with_permission_prompt(
                call,
                decision,
                Some(&prompt_mcp),
                Some(prompt_tool),
                &mut resolved_prompt_tool.borrow_mut(),
                || cancel.is_cancelled(),
                || {
                    permission_prompt::resolve_permission_prompt_tool(
                        prompt_tool,
                        &permission_prompt::McpRegistryPermissionPrompt::descriptors(&prompt_mcp),
                    )
                    .map(|_| ())
                },
                |call| registry.execute_with_progress(call, cancel, Some(&mut *progress)),
            );
            if let Err(error) =
                registry.apply_host_permission_updates(&dispatched.permission_updates)
            {
                eprintln!("codeness: could not apply host permission updates: {error:#}");
            }
            *pending_denial_ref.borrow_mut() =
                permission_denial_for_status(call, dispatched.status);
            return dispatched.result;
        }
        // No prompt can be shown: take the pre-existing path, which
        // leaves a `NeedsApproval` outcome to render legacy's ask
        // text. Going through the approver here would fold it into
        // `PromptsUnavailable`/`AUTO_REJECT_MESSAGE`, which legacy
        // reserves for async subagents — see the pin cited above.
        if !can_prompt {
            let dispatched = tool_loop::dispatch_one(call, decision, |call| {
                registry.execute_with_progress(call, cancel, Some(&mut *progress))
            });
            *pending_denial_ref.borrow_mut() =
                permission_denial_for_status(call, dispatched.status);
            return dispatched.result;
        }
        let approvals = approvals.clone();
        let roots = roots.clone();
        let dispatched = tool_loop::dispatch_call_with_approval(
            call,
            decision,
            |call| {
                let subject = ["file_path", "notebook_path", "path"]
                    .iter()
                    .find_map(|key| call.input.get(*key).and_then(|v| v.as_str()));
                // Legacy's `fileExists` decides `Create file` vs
                // `Overwrite file` (`FileWritePermissionRequest.tsx:84-94`).
                // Checked against every registered workspace root;
                // `path_exists` only drives the headline label, never
                // a permission outcome, so a subject outside all
                // roots mislabels cosmetically and is not a gate.
                let path_exists = subject.is_some_and(|raw| {
                    let requested = std::path::Path::new(raw);
                    roots.iter().any(|root| {
                        if requested.is_absolute() {
                            requested.exists()
                        } else {
                            root.join(requested).exists()
                        }
                    })
                });
                let request = tty::ApprovalRequest::new(call, decision, path_exists);
                match tty::request_approval(&request) {
                    Ok(Some(answer)) => {
                        if let tty::ApprovalAnswer::Accepted {
                            persist: Some(persist),
                        } = &answer
                        {
                            let mut slot = approvals
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            record_approval_persist(&mut slot, persist);
                            if let Some(mode) = slot.mode
                                && let Some(control) = &live_for_approval
                            {
                                control.set_host_mode(mode);
                            }
                        }
                        answer.outcome()
                    }
                    // No terminal: legacy headless auto-rejects with
                    // `AUTO_REJECT_MESSAGE`. This `None` is that
                    // contract; `dispatch_call_with_approval` folds
                    // it into `PromptsUnavailable` (`tool_loop.rs:182-192`).
                    Ok(None) => permissions::ApprovalOutcome::Unavailable,
                    // Ctrl+C at the prompt. Legacy's abort path ends
                    // the turn; rejecting the call is the conservative
                    // half of that until the abort is threaded whole.
                    Err(_) => permissions::ApprovalOutcome::Rejected,
                }
            },
            |call| registry.execute_with_progress(call, cancel, Some(&mut *progress)),
        );
        *pending_denial_ref.borrow_mut() =
            permission_denial_for_status(call, dispatched.status);
        dispatched.result
    };
    let pre = match pre {
        Ok(run) => run,
        Err(error) => {
            executor.complete(streaming_tool_executor::Completion::new(
                &call.id,
                ToolResult::failure(&call.id, format!("pre-tool hook failed: {error:#}")),
            ));
            return Ok(());
        }
    };
    // The PreToolUse permission answer, composed with the settings rules at
    // the one place this call's permission is decided (`toolHooks.ts:332-433`).
    let hook_permission = pre.permission;
    let actual = match pre.outcome {
        HookOutcome::Block { reason } => {
            executor.complete(streaming_tool_executor::Completion::new(
                &call.id,
                ToolResult::failure(&call.id, format!("tool blocked by hook: {reason}")),
            ));
            return Ok(());
        }
        HookOutcome::Modified { payload } => {
            if !payload.is_object() {
                executor.complete(streaming_tool_executor::Completion::new(
                    &call.id,
                    ToolResult::failure(&call.id, "hook modification requires object tool input"),
                ));
                return Ok(());
            }
            actual.input = payload;
            actual
        }
        HookOutcome::Allow | HookOutcome::Diagnostic { .. } => actual,
    };
    // Only calls supported by LocalTools' private worker fork run off-thread.
    // Executor-level concurrency safety is broader: ToolSearch and MCP resource
    // reads may overlap siblings, but need ToolRegistry dispatch for references
    // and the live MCP registry. Classify the final post-hook input here rather
    // than trusting the scheduler's pre-hook snapshot.
    let snapshot = registry
        .approvals
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let policy = registry.live_call_policy(permissions, &snapshot);
    // The PreToolUse composition (`toolHooks.ts:332-433`): the hook's
    // permission answer plus the settings deny/ask rules over the input it
    // rewrote. Until this wiring `run_tool_hook` computed the answer and this
    // decision dropped it, so a hook `allow` still prompted and a hook `deny`
    // still ran.
    let composition = permissions::resolve_hook_permission_for_call(
        hook_permission.as_ref(),
        &actual,
        &PermissionContext::default(),
        &policy,
        tool_requires_interaction(&actual.name),
        false,
    );
    let decision = composition.decision;
    if tools::can_execute_on_local_fork(
        &actual.name,
        &actual.input,
        decision == permissions::PermissionDecision::Allow,
    ) {
        let mut fork = registry.local.fork();
        let call = actual;
        let token = cancel.clone();
        let abort = std::sync::Arc::clone(&start.abort);
        let sender = executor.sender();
        let id = call.id.clone();
        let reporter = reporter.clone();
        std::thread::spawn(move || {
            let mut report = WorkerReport::new(sender, id);
            let body = std::panic::AssertUnwindSafe(|| {
                let mut tick = || {
                    if let Some(reporter) = &reporter {
                        reporter.tick();
                    }
                };
                let result = tool_loop::dispatch_one(&call, decision, |call| {
                    fork.execute_with_cancel_progress(
                        call,
                        || token.is_cancelled() || abort.load(std::sync::atomic::Ordering::SeqCst),
                        &mut tick,
                    )
                })
                .result;
                let meta_notes = fork.take_meta_notes();
                let worktree_change = fork.take_worktree_change();
                report.send(streaming_tool_executor::Completion {
                    id: call.id.clone(),
                    result,
                    progress: Vec::new(),
                    attachment: Some(ToolWorkerAttachment {
                        fork: Some(fork),
                        created_file: None,
                        meta_notes,
                        worktree_change,
                    }),
                });
            });
            // A panic is not fatal to the batch: `WorkerReport`'s
            // Drop sends the failure completion on the unwind path.
            let _ = std::panic::catch_unwind(body);
        });
    } else {
        // This path runs on the driver thread, so a live frame can be written
        // through the same output transaction instead of waiting for the next
        // `next_action` pump. `tick` borrows `tx` only while `scoped` runs.
        let emit_error = std::cell::RefCell::new(None);
        let mut tick = || {
            let Some(reporter) = &reporter else { return };
            let Some(message) = reporter.tick_frame() else {
                return;
            };
            let frame = message.to_frame();
            if let Err(error) =
                tx.emit_tool_progress(&frame, output_metadata(state, Some(&message.tool_use_id)))
            {
                *emit_error.borrow_mut() = Some(error);
            }
        };
        // A hook-composed answer is final: legacy only reaches `canUseTool`
        // for a would-ask call, so a hook `allow` that survived the settings
        // rules executes here and a deny never prompts
        // (`toolHooks.ts:378-385`, `:408-411`).
        let result = match decision.outcome() {
            permissions::PermissionOutcome::NeedsApproval => {
                scoped(&actual, registry, &mut tick, decision)
            }
            permissions::PermissionOutcome::Allow => {
                tool_loop::dispatch_one(&actual, decision, |call| {
                    registry.execute_with_progress(call, cancel, Some(&mut tick))
                })
                .result
            }
            // The composition's own text when the hook (or an overriding
            // rule) supplied one, else the carrier's, exactly like
            // `tool_loop::denied_result`.
            permissions::PermissionOutcome::Deny | permissions::PermissionOutcome::Unknown => {
                if decision.outcome() == permissions::PermissionOutcome::Deny {
                    *pending_denial.borrow_mut() =
                        permission_denial_for_status(&actual, tool_loop::DispatchStatus::Denied);
                }
                let text = composition
                    .text(&actual.name)
                    .unwrap_or_else(|| tool_loop::unknown_tool_message(&actual.name));
                ToolResult::failure(&actual.id, text)
            }
        };
        drop(tick);
        if let Some(denial) = pending_denial.into_inner() {
            tx.stats_mut()
                .permission_denials
                .get_or_insert_with(Vec::new)
                .push(denial);
        }
        let emit_error = emit_error.into_inner();
        let meta_notes = registry.local.take_meta_notes();
        let worktree_change = registry.local.take_worktree_change();
        let progress = registry.take_mcp_progress();
        let created_file = if actual.name == "Write" && !result.is_error && tty::stream_band_live()
        {
            result
                .content
                .strip_prefix("File created successfully at: ")
                .and_then(|name| {
                    let workspace = registry.local.workspace();
                    let path = workspace.root().join(name);
                    let content = workspace.snapshot(&path)?;
                    let display = path
                        .strip_prefix(workspace.root())
                        .unwrap_or(&path)
                        .to_string_lossy();
                    Some(tty::CreatedFilePreview::new(&display, content))
                })
        } else {
            None
        };
        executor.complete(streaming_tool_executor::Completion {
            id: start.id.clone(),
            result,
            progress,
            attachment: Some(ToolWorkerAttachment {
                fork: None,
                created_file,
                meta_notes,
                worktree_change,
            }),
        });
        // The tool may already have changed the workspace. Publish its real
        // completion before reporting an unrelated progress-output failure.
        if let Some(error) = emit_error {
            return Err(error);
        }
    }
    Ok(())
}

/// The `Message[]` projection session memory's threshold predicates read.
///
/// Legacy's `Message` carries a transcript `uuid`, which is what
/// `countToolCallsSince` anchors on and what `lastSummarizedMessageId` stores.
/// `api::RichMessage` has no such field, so the position is the identity: it is
/// stable while history only appends, and after a compaction that rewrites the
/// list the old anchor is simply absent — the same "count nothing since the
/// anchor" result legacy gets when its stored uuid no longer exists.
fn session_memory_messages(
    conversation: &[api::RichMessage],
    assistant_tail: Option<&api::RichMessage>,
) -> Vec<session_memory::SessionMessage> {
    conversation
        .iter()
        .chain(assistant_tail)
        .enumerate()
        .map(|(index, message)| {
            let assistant = message.role == "assistant";
            session_memory::SessionMessage {
                uuid: Some(format!("message-{index}")),
                kind: if assistant {
                    session_memory::MessageKind::Assistant
                } else {
                    session_memory::MessageKind::Other
                },
                // An assistant turn's content is always an array on this side
                // (`RichMessage.content: Vec<..>`), matching the JS
                // `Array.isArray(content)` arm rather than the non-array
                // fall-through that keeps walking back.
                assistant_content: assistant.then(|| {
                    message
                        .content
                        .iter()
                        .map(|block| match block {
                            api::ContentBlock::ToolUse(_) => {
                                session_memory::AssistantBlock::ToolUse
                            }
                            _ => session_memory::AssistantBlock::Other,
                        })
                        .collect()
                }),
            }
        })
        .collect()
}

/// `src/query.ts:1001-1008` — `executePostSamplingHooks` for this build's one
/// registered consumer, session-memory extraction (`setup.ts:294` pushes
/// `extractSessionMemory`). Legacy runs the hooks after every completed model
/// response, BEFORE the tool batch and before the assistant message is committed
/// to the transcript; the call site in [`ask_rich`] sits at that exact position.
///
/// Advisory by contract: legacy wraps each hook in `try { await hook() } catch
/// { logError }`, so nothing here may fail the turn. The legacy `logEvent`
/// telemetry call is reproduced at the one place that sink exists
/// (`telemetry::log_otel_event`), which this build deliberately leaves inert —
/// see that function's own note.
///
/// Divergences recorded in the lane notes: `runForkedAgent` is this tree's
/// `SubagentRunner` (the same sink `/memory extract` uses), so the fork runs
/// synchronously rather than fire-and-forget; and `SubagentRequest` has no
/// `canUseTool` seam, so the child's `Edit` is narrowed by the `tools` list and
/// `acceptEdits`, not by legacy's exact-path predicate.
fn maybe_run_session_memory(
    registry: &mut ToolRegistry,
    state: &SessionState,
    conversation: &[api::RichMessage],
    turn: &api::ProviderTurn,
) {
    if !registry.session_memory.registered() || !registry.session_memory.gate_enabled() {
        return;
    }
    // Legacy always has `getSessionId()`; a sessionless run has no id to build
    // the memory path from, so the hook is skipped rather than guessing one.
    let Some(session) = state.session.as_ref() else {
        return;
    };
    let Ok(config_home) = registry.local.config_home() else {
        return;
    };
    let Ok(project_dir) = std::env::current_dir() else {
        return;
    };

    let mut messages = session_memory_messages(conversation, None);
    messages.push(session_memory::SessionMessage::assistant(
        &format!("message-{}", messages.len()),
        Some(
            turn.content
                .iter()
                .map(|block| match block {
                    api::ContentBlock::ToolUse(_) => session_memory::AssistantBlock::ToolUse,
                    _ => session_memory::AssistantBlock::Other,
                })
                .collect(),
        ),
    ));

    // `tokenCountWithEstimation(messages)`: the newest response's usage when
    // there is one (JS `getTokenCountFromUsage` = input + cache + output),
    // otherwise the same rough estimator auto-compact uses.
    let current_token_count = match turn.usage.as_ref().map(attachments::token_count_from_usage) {
        Some(tokens) => i64::try_from(tokens).unwrap_or(i64::MAX),
        None => {
            let mut with_turn = conversation.to_vec();
            with_turn.push(turn.assistant_message());
            compact::estimate_rich_messages_tokens(&with_turn)
        }
    };

    let context = session_memory::ExtractionContext {
        query_source: "repl_main_thread",
        gate_enabled: registry.session_memory.gate_enabled(),
        remote_config: registry.session_memory.remote_config(),
        config_home: &config_home,
        project_dir: &project_dir,
        session_id: &session.id,
        current_token_count,
        now_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_millis() as u64)
            .unwrap_or_default(),
    };

    // Legacy's fork inherits the parent's full system prompt through
    // `createCacheSafeParams`; `default_system_text()` is this registry's
    // rendered equivalent (sections + append + MCP instructions).
    let system_prompt = registry
        .default_system_text()
        .unwrap_or_else(|| "Update only the supplied session-memory file.".to_owned());
    let session_id = session.id.clone();
    let cwd = project_dir.clone();
    let mut run_fork = |request: &session_memory::ForkRequest| -> Result<(), String> {
        let child = agents::SubagentRequest {
            agent_id: format!("session-memory-{session_id}"),
            session_id: session_id.to_owned(),
            parent_tool_use_id: None,
            agent_type: "session-memory".to_owned(),
            system_prompt: system_prompt.clone(),
            initial_instructions: agents::SubagentInitialInstructions::Load,
            builtin_identity: None,
            model_from_agent_selector: false,
            prompt: request.prompt.clone(),
            // Legacy's `createMemoryFileCanUseTool` allows the `Edit` tool on
            // exactly the memory path and denies everything else. The `tools`
            // list is the runner's available narrowing; the path half has no
            // seam on `SubagentRequest` (documented in the lane notes).
            tools: vec![session_memory::FILE_EDIT_TOOL_NAME.to_owned()],
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: Some("acceptEdits".to_owned()),
            max_turns: Some(8),
            cwd: cwd.clone(),
            additional_contexts: Vec::new(),
            initial_user_message: None,
            is_async: false,
            background: false,
            parent_advertised_tools: Some(vec![session_memory::FILE_EDIT_TOOL_NAME.to_owned()]),
            critical_system_reminder: None,
        };
        registry
            .local
            .run_subagent_request(&child)
            .map(|_| ())
            .map_err(|error| error.to_string())
    };

    let outcome = registry
        .session_memory
        .run_post_sampling(&context, &messages, &mut run_fork);
    if matches!(outcome, session_memory::ExtractionOutcome::Extracted { .. }) {
        // `logEvent('tengu_session_memory_extraction', …)`; the last message's
        // usage and the resolved config, exactly as legacy reports them.
        let mut metadata = serde_json::Map::new();
        if let Some(usage) = turn.usage.as_ref() {
            for field in [
                "input_tokens",
                "output_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ] {
                if let Some(value) = usage.get(field) {
                    metadata.insert(field.to_owned(), value.clone());
                }
            }
        }
        let config = registry.session_memory.state().config();
        metadata.insert(
            "config_min_message_tokens_to_init".to_owned(),
            serde_json::json!(config.minimum_message_tokens_to_init),
        );
        metadata.insert(
            "config_min_tokens_between_update".to_owned(),
            serde_json::json!(config.minimum_tokens_between_update),
        );
        metadata.insert(
            "config_tool_calls_between_updates".to_owned(),
            serde_json::json!(config.tool_calls_between_updates),
        );
        crate::telemetry::log_otel_event("tengu_session_memory_extraction", &metadata);
    }
}

#[allow(clippy::too_many_arguments)]
fn ask_rich(
    client: &ApiClient,
    messages: &mut Vec<Message>,
    state: &mut SessionState,
    writer: &OutputWriter,
    registry: &mut ToolRegistry,
    permissions: &Permissions,
    cancel: &api::CancellationToken,
    queue: &TurnQueue,
    sdk_permission: Option<&print_io::SharedSdkRemoteIo>,
    api_error_owner: Option<&HeadlessPromptApiError>,
    rollback_len: &mut usize,
    prompt_images: &[api::ContentBlock],
    prompt_is_meta: Option<bool>,
) -> Result<()> {
    let prompt = messages.last().context("missing latest user message")?;
    // `onQueryImpl`'s IDE preparation (`REPL.tsx:2695-2704`), in legacy's
    // order: drain the IDE's selection notification + reset the diagnostic
    // baseline, then close any diff tabs left open from the previous prompt.
    // Both no-op without a connected `ide` client.
    registry.begin_ide_query();
    registry.close_ide_diffs();
    let mut conversation = if let Some(session) = &state.session {
        session::replay_history_for_provider(
            &messages[..messages.len() - 1],
            &registry.history,
            session.metadata.rich_provider,
            client.api_format(),
        )?
    } else {
        session::reconcile_rich_history(&messages[..messages.len() - 1], &registry.history)
    };
    let mut prior_history_len = conversation.len();
    let mut last_completed_tool = None;
    // `provisionContentReplacementState(initialMessages, initialContentReplacements)`
    // (`toolResultStorage.ts:447-461`, called by `REPL.tsx:1535-1537`):
    // provision the per-thread budget state ONCE, before this turn's tool
    // results exist. Prior messages are frozen -- every id already in the
    // transcript was sent to the model once, so it must never be retro-replaced
    // (that would change an already-cached prefix). With no history this is the
    // same empty state as `createContentReplacementState`. The records are the
    // `content-replacement` entries this session wrote on earlier turns
    // (`Session::content_replacement_records`): they populate the replacement
    // map so a resumed thread re-applies the exact preview bytes it showed
    // before. Records for ids no longer in `conversation` are pruned by
    // reconstruction.
    if registry.budget.enabled {
        if registry.budget.tool_results_dir.is_none() {
            registry.budget.tool_results_dir = tool_result_budget_dir();
        }
        let records = state
            .session
            .as_ref()
            .map(Session::content_replacement_records)
            .unwrap_or_default();
        registry.budget.provision(&conversation, &records);
    }
    let mut user_message = RichMessage::user(prompt.content.clone());
    user_message.is_meta = prompt_is_meta;
    user_message.content.extend_from_slice(prompt_images);
    conversation.push(user_message);
    // Legacy computes `getAttachments` on every user turn (`processUserInput` ->
    // `getAttachmentMessages`), which is what expands `@path` into the file's
    // bytes, resolves `@name` against the active agents, and re-reports a file
    // that changed on disk after the model saw it. Two consequences of this call
    // not having existed: the literal text `@docs/foo.md` was sent to the model
    // instead of the file, and `Read(secrets/**)` did not stop `@secrets/key`
    // from being expanded, because the deny hook was the only enforcement point
    // on that path (`attachments.ts:1906-1910` checks it and nothing else does).
    //
    // Scoped so the field borrows end here: `registry` is used for the rest of
    // this function's body, and destructuring it holds those fields.
    //
    // The turn state is computed BEFORE the destructuring, because
    // `attachment_turn_state` reads `definitions` (for the Bash gate) and the sink,
    // and the `&mut` borrow of `read_file_state` below would otherwise conflict.
    // Clone the owned IDE handles before `attachment_turn_state` borrows
    // `registry` immutably; the locals outlive `turn_state`, which borrows them.
    let ide_selection = registry.ide_selection.clone();
    let ide_name = registry.ide_name.clone();
    let ide_diagnostics = registry.ide_diagnostics.clone();
    let (mut turn_state, diagnostics_sink) = registry.attachment_turn_state(
        registry.max_budget_usd,
        api::ProviderAccounting::total_cost_usd(),
    );
    // Point the state at the owned clone. `turn_state` borrows `diagnostics_sink`,
    // which lives until this function returns, so the borrow is sound and the
    // registry it resolves to is the one the language servers write into.
    turn_state.diagnostics_sink = diagnostics_sink.as_ref();
    turn_state.async_hook_registry = Some(registry.hooks.async_hook_registry());
    turn_state.ide_selection = ide_selection.as_ref();
    turn_state.ide_name = ide_name.as_deref();
    turn_state.ide_diagnostics = ide_diagnostics.as_ref();
    // ---------------------------------------------------------------------
    // The MODE half of the turn state, which was empty until now.
    //
    // `PromptTurnState::default()` says "Every producer contributes nothing", and on
    // this path that was literally true: `turn_state.mode` stayed `None`, so
    // `get_plan_mode_attachments` returned on its very first test
    // (`if state.mode != "plan"`) and the plan-mode family emitted nothing no matter
    // what the session was doing.
    //
    // The data was already here. `registry.local.plan_state()` holds the live
    // `PermissionMode` — it is WRITTEN at startup (`:439`
    // `plan_state_mut().set_mode(resolved_mode.mode)`) and again on every
    // interactive mode switch (`:955`). So this is a read, not new plumbing.
    //
    // Scope, stated deliberately: only the fields whose source of truth is MEASURED
    // to exist are filled. Re-measured at HEAD (round 76) — this list is the
    // CURRENT state, not the state when this block was written. THIRTEEN fields
    // are assigned in this function; only `verify_plan` and `critical_reminder`
    // are still `default()`. `verify_plan` needs a session-level source this call
    // site does not have; `critical_reminder` is `None` by parity — legacy sets it
    // only on a subagent's context (`runAgent.ts:711-712`), and the child loop in
    // `subagent_runner.rs` carries it. `reminders`, `tasks`, `todos` and the three token counters
    // WERE on this list and have since been wired below; leaving them here made
    // the next lane re-derive work that was already done.
    let plan_mode_state = plan_mode_render_state(
        registry.local.plan_state().mode(),
        registry.local.plan_state().has_exited_plan_mode(),
    );
    turn_state.mode = Some(&plan_mode_state);
    // The plan file the instructions point at. Bound to a local `String` first:
    // `turn_state.plan_file_path` is a `&str` that must stay live across the `&mut`
    // destructure below, so it can point neither into the registry (E0502) nor own
    // its text (E0308). A local that outlives the state satisfies both.
    //
    // `getPlanFilePath(agentId)` (`src/utils/plans.ts:100-110`) is
    // `join(getPlansDirectory(), planSlug + '.md')` for the main thread. Emitting
    // the bare SLUG here (what this line used to do) put
    // `create your plan at 1793359441656-17600-0` on the wire: no directory, no
    // `.md`, a path that cannot be opened. Both halves now come from the registry
    // — `plan_file_path()` is the port of that join and is the SAME path the
    // Write/Edit gate and `ExitPlanMode` use, so the instructions cannot point
    // somewhere the tool will refuse.
    let plan_file = registry
        .local
        .plan_state()
        .plan_file_path()
        .map(|path| path.to_string_lossy().into_owned());
    if let Some(path) = plan_file.as_deref() {
        turn_state.plan_file_path = path;
    }
    // `getPlan(agentId) !== null` (`attachments.ts:1209`, `:1236`) — whether the
    // plan file has been written yet. It selects the plan-file sentence in the
    // instructions ("A plan file already exists at …" vs "No plan file exists
    // yet") and gates the re-entry attachment (`:1214`), so leaving it at
    // `default()`'s `false` told the model no plan existed even when one did.
    turn_state.plan_exists = registry.local.plan_state().read_plan().is_some();
    // `output_style` (`attachments.ts:1595-1610`, emitted at `:950` for the main
    // thread only — and `ask_rich` IS the main thread, `agent_id` stays `None`).
    //
    // Same borrow shape as `plan_slug` above, and for the same reason: the field
    // is a `&'a str`, so the text must be owned by a local that outlives the
    // `&mut` destructure rather than by the registry it was read from.
    //
    // The value is the RAW merged setting, not `output_styles::load`'s resolved
    // `OutputStyle` the system prompt carries — see the `output_style_setting`
    // field's doc comment. The producer renders only the two built-in names, so
    // a resolved-but-not-builtin style would produce an attachment that renders
    // nothing, while legacy emits the setting string verbatim and lets that same
    // renderer decide.
    let output_style = registry.output_style_setting.clone();
    if let Some(style) = output_style.as_deref() {
        turn_state.output_style = Some(style);
    }
    // `date_change` (`attachments.ts:1414-1418`, emitted at `:830`).
    //
    // The producer's input is `getLocalISODate()` (`src/constants/common.ts:4-15`),
    // NOT the memoized `getSessionStartDate()` the system prompt's `Date:` line
    // uses. The difference is the whole point: this attachment exists to notice
    // that midnight passed mid-session, so it must read the clock fresh every
    // turn while the prompt keeps the stale date for prompt-cache stability
    // (`attachments.ts:1400-1412`).
    //
    // `get_local_iso_date` is that accessor: `CLAUDE_CODE_OVERRIDE_DATE` first,
    // else the local wall clock. Owned into locals for the same borrow reason as
    // the two fields above — and `last_emitted_date` is read here, before the
    // turn mutates it, because the producer compares the two.
    let current_date = get_local_iso_date();
    turn_state.current_date = Some(&current_date);
    let last_emitted_date = registry.last_emitted_date.clone();
    if let Some(last) = last_emitted_date.as_deref() {
        turn_state.last_emitted_date = Some(last);
    }
    // The history every reminder counter in this family walks backwards.
    //
    // The slice is the provider history AS IT STOOD BEFORE this prompt, which is
    // what legacy passes (`handlePromptSubmit.ts:484` hands `getAttachments` the
    // transcript, and the turn's own messages are appended from the result
    // afterwards) — hence `prior_history_len`, captured above before the prompt
    // was pushed.
    //
    // Assembled once, owned into a local for the same borrow reason as the fields
    // above, and handed to EVERY producer through `turn_state.messages`. Leaving
    // it empty is not a neutral placeholder: `reminder_type_for` then answers
    // "full" on every turn and `get_plan_mode_attachment_turn_count` never sees
    // the attachment it is meant to throttle on, so the plan-mode reminder is
    // re-sent in full on every single turn.
    let turn_messages = registry
        .turn_history
        .messages(&conversation[..prior_history_len]);
    turn_state.messages = &turn_messages;
    // `todo_reminders` (`attachments.ts:891-895`) — one label that selects
    // between `get_task_reminder_attachments` and `get_todo_reminder_attachments`
    // on `isTodoV2Enabled()`, so BOTH the env and the list it emits have to be
    // supplied or the label contributes nothing.
    //
    // The reminder gate reads the tools THIS REQUEST advertises, not every
    // definition the registry owns. A task tool hidden behind ToolSearch must
    // not trigger a reminder that tells the model to call it directly.
    let carried = state
        .session
        .as_ref()
        .map(tool_discovery::session_discovered)
        .unwrap_or_default();
    let prompt_search_enabled = tool_discovery::enabled(
        client,
        &registry.definitions,
        &registry.deferred_tools,
        permissions,
    );
    let advertised: Vec<String> = tool_discovery::request_tools(
        &registry.definitions,
        &registry.deferred_tools,
        &conversation,
        &carried,
        prompt_search_enabled,
        permissions,
    )
    .into_iter()
    .map(|definition| definition.name)
    .collect();
    let todo_v2_enabled = tools::todo_v2_enabled_for_session(registry.interactive);
    let reminder_env = reminder_env(
        &advertised,
        todo_v2_enabled,
        // Legacy's `process.env.USER_TYPE === 'ant'`, read live. `api`'s own
        // accessor is private to that module; this is the same strict-equality
        // rule, and the same one `system_prompt::PromptInput::internal_user`
        // uses for the identical check.
        std::env::var("USER_TYPE").as_deref() == Ok("ant"),
    );
    turn_state.reminders = Some(&reminder_env);
    // `appState.todos[agentId ?? sessionId] ?? []`: `ask_rich` is the main thread,
    // so the key is the session id — which is exactly the list `LocalTools::todos`
    // holds.
    let todos = todos_as_json(registry.local.todos());
    turn_state.todos = Some(&todos);
    // `listTasks(getTaskListId())`. A store that cannot be built (no config home)
    // yields an empty list, which is legacy's answer when the task directory is
    // unreadable (`tasks.ts:446-450` catches the readdir failure and returns []).
    // It is NOT `[]` by invention: `TaskStore::list` is the port of `listTasks`.
    let tasks = registry
        .local
        .task_store()
        .map(|store| tasks_as_json(&store.list()))
        .unwrap_or_default();
    turn_state.tasks = &tasks;
    // `mcp_resources` (`attachments.ts:778-779`) — the `@server:uri` mention
    // label. The producer is wired in `prompt_turn_attachments_with_state`, but
    // it only runs when this field is `Some`, and nothing installed it, so
    // `extract_mcp_resource_mentions`' output was never consumed on a live turn:
    // an `@server:uri` prompt sent only the literal mention text.
    //
    // The registry handle is `Arc`-cloned BEFORE the destructure below for the
    // same reason the diagnostics sink is: the source answers from the live
    // `McpRegistry`, not a snapshot, and holding a clone keeps that possible
    // while `registry.local`/`read_file_state` are borrowed.
    //
    // A session with no MCP servers is not a special case — `is_connected`
    // answers false for every mention, which is legacy's `mcpClients || []`
    // (`:2000`).
    let mcp_source = attachments::mcp_resource_source(std::sync::Arc::clone(&registry.mcp));
    turn_state.mcp_resources = Some(&mcp_source);
    // `token_usage` (`attachments.ts:3805-3822`, emitted at `:965` for the main
    // thread only) — the last main-thread producer whose inputs this call site
    // can actually answer.
    //
    // All four inputs are legacy's own reads:
    //   * `used_tokens` — `tokenCountFromLastAPIResponse`: the newest assistant
    //     turn's full usage, not the input half alone.
    //   * `context_window` / `effective_window` — the raw model window and the
    //     post-reserve window. Two fields because the producer family asks two
    //     different questions of them: `token_usage` reports the effective one as
    //     its denominator, while `compaction_reminder` gates on the RAW one being
    //     at least 1M. Collapsing them would either hide the compaction reminder
    //     on every 1M model or report a total the model can never reach.
    //   * `token_usage_enabled` — `CLAUDE_CODE_ENABLE_TOKEN_USAGE_ATTACHMENT`,
    //     read live; an unset variable is the off default.
    let used_tokens = registry
        .last_usage
        .as_ref()
        .map(crate::attachments::token_count_from_usage)
        .unwrap_or(0);
    let live_model = client.model();
    let context_window = compact::model_context_window(&live_model).max(0) as u64;
    let effective_window = effective_window_for_model(&live_model);
    turn_state.used_tokens = used_tokens;
    turn_state.context_window = context_window;
    turn_state.effective_window = effective_window;
    turn_state.token_usage_enabled =
        config::env_truthy("CLAUDE_CODE_ENABLE_TOKEN_USAGE_ATTACHMENT");
    // `skill_listing` (`attachments.ts:873`; the producer at `:2659-2749`).
    // `with_skill_listing` is the one place the four inputs are assembled
    // (`attachments.rs:6861`), and without it the label never runs at all:
    // `prompt_turn_attachments` gates it on `skill_listing_state.is_some()`
    // (`attachments.rs:7222`), which only this call sets.
    //
    // The four inputs are legacy's own reads:
    //   * `commands` — `getSkillToolCommands(cwd)` (`:2674-2680`), the port's
    //     `skills::skill_tool_commands`. MCP skill commands are NOT added:
    //     `getMcpSkillCommands` has no port, so this is the file catalog rather
    //     than a second, partial discovery walk that could disagree with the
    //     `Skill` tool about which skills exist.
    //   * `context_window` — `getContextWindowForModel(options.mainLoopModel,
    //     getSdkBetas())` (`:2734-2737`), the SAME source the `context_window`
    //     field above is read from (`compact::model_context_window` of
    //     `client.model()`, `main.rs:16527`). Deliberately the raw window, not
    //     `effective_window`: the producer asks how much listing the model may
    //     be told about, not how much of the window this turn may spend.
    //   * `skill_tool_available` — `options.tools.some(t =>
    //     toolMatchesName(t, SKILL_TOOL_NAME))` (`:2664-2669`), read off the
    //     advertised pool exactly as `bash_tool_available` is.
    //   * `skill_listing_state` — the process-wide sent set (`:2597-2633`),
    //     which is what keeps a later turn from re-announcing the whole list.
    let skill_tool_available = registry
        .definitions
        .iter()
        .any(|definition| definition.name == attachments::SKILL_TOOL_NAME);
    let skill_cwd = registry.local.workspace().root().to_path_buf();
    turn_state = attachments::with_skill_listing(
        turn_state,
        crate::skills::skill_tool_commands_with_plugin_dirs(&skill_cwd, &registry.plugin_dirs),
        Some(context_window),
        skill_tool_available,
    );
    // The two feature-gated producers that share this main-thread block.
    //
    // `output_token_usage` sits behind `feature('TOKEN_BUDGET')`, and that macro
    // has no surviving definition in this restored tree — the oracle stubs answer
    // `() => false` for every flag — so `false` is the only evidence-backed value,
    // exactly as `feature_compaction_reminders` above is left `false`. The three
    // counters it would read (`getCurrentTurnTokenBudget`, `getTurnOutputTokens`)
    // have no Rust port at all: there is no per-turn output-token snapshot, so
    // there is nothing to supply even if the flag were on.
    //
    // `auto_compact_enabled` has a real predicate (`is_auto_compact_enabled`), but
    // its only consumer in this family is `compaction_reminder`, which is itself
    // gated behind `feature('COMPACTION_REMINDERS')` — off here — so setting it
    // would change no bytes. Left `default()` and named here rather than wired
    // into a dead gate.
    //
    // ONE TRAP, stated so the next lane does not walk into it: `used_tokens` above
    // is legacy's `tokenCountFromLastAPIResponse`, which is what `token_usage`
    // reads. The OTHER consumer of this field, `compaction_reminder`, calls
    // `tokenCountWithEstimation` instead (`attachments.ts:3949`) — the same base
    // plus a rough estimate of the messages after it. While
    // `feature_compaction_reminders` is false the difference is unobservable.
    // Anyone flipping that flag on must give that producer its own input rather
    // than reuse this one.
    // The producer's write-back, carried out of the `&mut` destructure below.
    let mut recorded_date: Option<String> = None;
    let mut recorded_turns: Option<Vec<attachments::TurnMessage>> = None;
    {
        let ToolRegistry {
            read_file_state,
            local,
            surfaced_memories,
            surfaced_memory_bytes,
            ..
        } = registry;
        // Fold in what the file tools read since the last turn. One-directional
        // by design: `Workspace::record_read` stays the write gate's source of
        // truth, and this cache only decides what the model has *seen*.
        read_file_state.merge_read_snapshots(local.workspace().read_snapshots(), cfg!(windows));
        // `homedir()` is a real input here, not decoration: `~` in a rule or an
        // `@`-mention is expanded against it. With no home directory the two
        // would silently resolve to the wrong place, so skip the whole step
        // rather than substitute a cwd and call it faithful.
        if let Some(home) = crate::config::home_dir() {
            let agent_types = local.agent_type_names();
            let deny_read = |path: &str| {
                // The subject arrives verbatim-prefixed (`\\?\C:\...`) because
                // `Workspace::root()` is canonicalized and `expand_path` joins
                // onto it, while the roots above are canonicalized *and*
                // unprefixed. Left as-is the two share no prefix:
                // `split_root_and_segments` reads the subject as rooted at `/`
                // and the cwd at `C:`, `posix_relative` escapes to `../...`, the
                // caller rejects it, and every relative `Read(...)` rule matches
                // nothing -- a deny that looks enforced while blocking zero
                // paths. Observed, not reasoned: the subject came out as
                // `\\?\C:\Users\Administrator\...\hidden.txt` against
                // `C:/Users/Administrator/...`.
                let subject = windows_unverbatim(path);
                permissions.denied_rule_matches(
                    "Read",
                    Some(&serde_json::json!({ "file_path": subject.as_ref() })),
                    None,
                )
            };
            let env = attachments::prompt_attachment_env_for_process(
                local.workspace().root(),
                &home,
                // `include_file_read_mitigation`: legacy's size/token warning on
                // an attachment it had to truncate.
                true,
            );
            let hooks = attachments::PromptAttachmentHooks {
                is_read_denied: Some(&deny_read as &dyn Fn(&str) -> bool),
                // `pathInAllowedWorkingPath` (`filesystem.ts:683`) is deliberately
                // left unset. In this build it is consulted only on the
                // nested-memory and dynamic-skill paths, and neither is emitted
                // from here (see `prompt_turn_attachments`), so supplying a
                // predicate would add a working-directory gate legacy does not
                // apply on the @-mention path. Not a dropped restriction -- the
                // restriction is a no-op for every attachment this produces.
                path_in_allowed_working_path: None,
                agent_types: &agent_types,
            };
            // The count is not surfaced: a non-zero value is the normal case with
            // attachments, and printing it would put noise on stderr for every
            // `@`-mention. NOT YET COVERED by a CLI-level test -- see
            // .loop/wave6-integration-queue.md, item "attachment wiring".
            let outcome = attachments::inject_prompt_attachments_with_state(
                &mut conversation,
                Some(&prompt.content),
                read_file_state,
                &env,
                &hooks,
                &turn_state,
            );
            let _injected = outcome.attachment_count;
            // Relevant-memory recall (`getRelevantMemoryAttachments`): rank
            // this session's memory files against the prompt and surface
            // the best matches into this turn. Built and tested long ago
            // but never wired — the producer chain (gate, routing, ranker
            // seam, surfacing filter) all existed with no caller. Gates
            // mirror the extract lane: auto-memory enabled plus the
            // `tengu_moth_copse` cached-GB flag (default false in this
            // build), the session byte budget, and the single-word skip
            // all live in `relevant_memories_prefetch_dirs`. Any failure
            // (settings resolution, selector call) surfaces nothing,
            // exactly like legacy's catch-to-empty selection.
            {
                let input_text: &str = &prompt.content;
                if let Ok(paths) = config::SettingsPaths::resolve_with_settings(None) {
                    let environment = capture_memory_environment();
                    let policy = config::local_policy_sources(&paths);
                    let merged = config::load_settings_with_errors(
                        &paths,
                        &config::enabled_setting_sources(),
                        &policy,
                        None,
                    )
                    .settings;
                    let auto_enabled =
                        prompt_memory::is_auto_memory_enabled(&environment, &merged);
                    let gate_on = merged
                        .get("cachedGrowthBookFeatures")
                        .and_then(|features| features.get("tengu_moth_copse"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let memory = prompt_memory::resolve_memory_directories(
                        &paths,
                        &environment,
                        Some(&home),
                        &policy,
                    );
                    let auto_mem_path = memory.source.to_string_lossy().into_owned();
                    let agent_defs = local.agent_memory_defs();
                    let workspace_root = local.workspace().root().to_path_buf();
                    let agent_memory_dir = |agent_type: &str, scope: &str| -> String {
                        let base = match scope {
                            "project" => workspace_root.join(".claude/agent-memory"),
                            "local" => workspace_root.join(".claude/agent-memory.local"),
                            _ => home.join(".claude/agent-memory"),
                        };
                        base.join(agent_type).to_string_lossy().into_owned()
                    };
                    if let Ok(dirs) = attachments::relevant_memories_prefetch_dirs(
                        Some(input_text),
                        auto_enabled,
                        gate_on,
                        *surfaced_memory_bytes,
                        &agent_defs,
                        &auto_mem_path,
                        &agent_memory_dir,
                    ) {
                        let mut recent_tools: Vec<String> = Vec::new();
                        for block in conversation.iter().rev().flat_map(|m| m.content.iter()) {
                            if let api::ContentBlock::ToolUse(call) = block {
                                let name = tools::canonical_tool_name(&call.name).to_owned();
                                if !recent_tools.contains(&name) {
                                    recent_tools.push(name);
                                }
                                if recent_tools.len() >= 10 {
                                    break;
                                }
                            }
                        }
                        let selector = ClientMemorySelector {
                            client,
                            cancel: cancel.clone(),
                        };
                        let mut selected: Vec<(String, f64)> = Vec::new();
                        for dir in &dirs {
                            for (path, mtime) in extract_memories::find_relevant_memories(
                                input_text,
                                std::path::Path::new(dir),
                                &recent_tools,
                                surfaced_memories,
                                &selector,
                            ) {
                                selected.push((path, mtime as f64));
                            }
                        }
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|elapsed| elapsed.as_millis() as f64)
                            .unwrap_or(0.0);
                        let recall = attachments::relevant_memories_turn_attachments(
                            &selected,
                            read_file_state,
                            surfaced_memories,
                            now_ms,
                        );
                        for attachment in &recall {
                            if let attachments::Attachment::RelevantMemories { memories } =
                                attachment
                            {
                                for memory in memories {
                                    surfaced_memories.insert(memory.path.clone());
                                    *surfaced_memory_bytes += memory.content.len();
                                }
                            }
                            let blocks =
                                attachments::attachment_content_blocks(attachment, &env);
                            if !blocks.is_empty() {
                                conversation.push(RichMessage::meta_blocks(blocks));
                            }
                        }
                    }
                }
            }
            // Store the date the producer recorded, even when it emitted nothing:
            // `setLastEmittedDate(currentDate)` runs on the first turn and on the
            // unchanged-date arm alike (`attachments.ts:1416-1418`, `:1420-1422`),
            // and skipping the first write is what would make every later turn
            // look like a midnight crossing.
            //
            // Held in a local past the destructure (which borrows `registry`
            // mutably for `read_file_state` and `local`) and applied below.
            recorded_date = outcome.updates.last_emitted_date;
            // Record this turn's attachment tags for the next turn's counters.
            // Legacy's `messages` array grows by exactly these turns, and the
            // record must be made even when the batch is EMPTY — an empty entry is
            // that turn's slot in the alignment
            // (`PromptTurnHistory::record`'s contract).
            recorded_turns = Some(outcome.attachment_turns);
        }
    }
    if let Some(date) = recorded_date {
        registry.last_emitted_date = Some(date);
    }
    if let Some(turns) = recorded_turns {
        registry.turn_history.record(&turns);
    }
    registry.search_enabled = tool_discovery::enabled(
        client,
        &registry.definitions,
        &registry.deferred_tools,
        permissions,
    );
    registry.rebuild_search_pool(permissions);
    registry.references.clear();
    let mut options = RichOptions {
        tools: Vec::new(),
        reasoning_effort: registry.effort.clone(),
        thinking_mode: registry.thinking_mode.clone(),
        thinking_budget_tokens: registry.thinking_budget_tokens,
        task_budget: registry.task_budget,
        ..RichOptions::default()
    };
    let mut schema_retries: usize = 0;
    let max_schema_retries = structured_output_retry_limit();
    let mut output_limit_recoveries: usize = 0;
    let mut continuation = query_helpers::OutputContinuation::default();
    let mut final_answer = query_helpers::FinalAnswerRecovery::default();
    // Legacy `AutoCompactTrackingState` (`query.ts:207`) and the
    // `hasAttemptedReactiveCompact` cell (`:209`). The decision layer lives in
    // `compact::auto_compact_decision` / `compact::prompt_too_long_action`;
    // this loop only owns the state that persists across rounds.
    let mut auto_compact_tracking = compact::AutoCompactTracking::default();
    let mut reactive_compact = compact::ReactiveCompactState::new();
    // Legacy's `attemptWithFallback` (`query.ts:650-655,897`): the whole
    // request re-issues ONCE when `FallbackTriggeredError` fires, never more.
    let mut has_attempted_model_fallback = false;
    let mut stdout = writer.output_handle();
    let mut initial_stats = output::RunStats::default();
    initial_stats.session_id = Some(state.runtime_id());
    // Legacy `fast_mode_state: getFastModeState(mainLoopModel,
    // initialAppState.fastMode)` (`QueryEngine.ts:1147-1150`), read off the
    // client that will actually send this run's requests: every leg — the
    // `CLAUDE_CODE_DISABLE_FAST_MODE` gate, first-party availability, the
    // installed intent, the model and the cooldown — lives in
    // `ApiClient::fast_mode_state` (`src/utils/fastMode.ts:319-336`), so the
    // envelope's claim and the wire decision cannot drift apart.
    initial_stats.fast_mode_state = Some(client.fast_mode_state().to_owned());
    // Start the run's denial list before the transaction takes the stats;
    // run_executor_start appends calls rejected by the permission gate.
    initial_stats.permission_denials = Some(Vec::new());
    let mut tx = OutputTransaction::with_stats(writer, &mut stdout, initial_stats);
    let mut prompt_usage = tokens::PromptOutputUsage::default();
    let outcome = (|| -> Result<()> {
        // Legacy enforces `maxTurns` only when the caller supplied it. With no
        // ceiling the loop ends when the model stops requesting tools. Schema
        // rejection is bounded separately: `QueryEngine` counts
        // `StructuredOutput` calls and stops at `MAX_STRUCTURED_OUTPUT_RETRIES`
        // (default 5), so a model that never produces valid output cannot spin
        // forever here.
        let mut turn_index: usize = 0;
        // Verification gate state (per submitted prompt): set when a tool
        // batch edits a file, cleared when a later batch verifies (Bash /
        // PowerShell / LSP) after the last edit. At a tool-free finish with
        // edits still unverified, ONE reminder round is injected so the
        // model verifies before reporting done — prompt text alone proved
        // unreliable, and the loop otherwise ends at the first tool-free
        // reply even when nothing was ever checked after the edits.
        let mut unverified_edits = false;
        let mut verification_reminded = false;
        loop {
            if let Some(limit) = registry.max_turns {
                if turn_index >= limit {
                    bail!("Error: Reached max turns ({limit})");
                }
            }
            // Legacy's spend cap is checked at the TAIL of every iteration of the
            // `for await (const message of query(...))` consumer
            // (`src/QueryEngine.ts:971-1002`), so it is evaluated after each
            // assistant message AND after each tool_result the generator yields —
            // including any cost a sub-agent accumulated in between. This port's
            // loop is per-turn rather than per-message, so the two points below
            // together cover the same ground: here (cost recorded by the previous
            // turn's tool batch and sub-agents) and after this turn's usage lands
            // in the accumulator. `>=` is legacy's operator, not `>`.
            check_max_budget_usd(registry)?;
            turn_index += 1;
            auto_compact_tracking.record_compacted_turn();
            tx.stats_mut().num_turns = Some(turn_index as u64);
            let mut event_error = None;
            cancel.check()?;
            // `src/query.ts:1054-1060` — the yield point: await whatever the
            // PREVIOUS round's tool batch spawned, before this round's request
            // goes out. By now the worker has had the whole main response
            // (5-30 s of streaming per the legacy comment) to finish, so the
            // drain is a short safety-net wait; a late or failed summary is
            // advisory — legacy's `catch(() => null)` — and never fails the
            // turn it decorates. Emitted on the stream-json wire only: the
            // message is SDK-only and is never a persisted transcript entry.
            // Written as a raw NDJSON value through the transaction rather than
            // through `OutputTransaction`'s typed arms, because `output.rs`
            // (another lane's file) has no `StructuredMessage` arm for it.
            // Going through the transaction keeps the `--sdk-url` sink and the
            // ordinary stdout on one handle, so the line can neither bypass the
            // SDK socket nor deadlock against a second lock on it.
            if let Some((pending, ids)) = registry.summary_state.take() {
                if let Some(summary) = pending.resolve(tool_use_summary::DEFAULT_DRAIN_WAIT) {
                    if registry.stream {
                        let envelope = tool_use_summary::summary_envelope(
                            &summary,
                            &ids,
                            &api::new_uuid(),
                            &state.runtime_id(),
                        );
                        let _ = tx.emit_raw_value(&envelope);
                    }
                }
            }
            let _ = compact::maybe_time_based_microcompact(
                &mut conversation,
                None,
                Some("repl_main_thread"),
                &compact::TIME_BASED_MC_CONFIG_DEFAULTS,
            );
            let auto_compact_enabled = compact::is_auto_compact_enabled_for_process();
            let carried = state
                .session
                .as_ref()
                .map(tool_discovery::session_discovered)
                .unwrap_or_default();
            registry.refresh_mcp_definitions();
            let round_policy = registry.live_controls.as_ref().map(|control| {
                let mut policy = permissions.clone();
                policy.apply_mode(control.mode());
                policy
            });
            let request_permissions = round_policy.as_ref().unwrap_or(permissions);
            let (mut request_options, mut request_additions) = request_plan_for_turn(
                &registry.definitions,
                &registry.deferred_tools,
                &conversation,
                &carried,
                registry.search_enabled,
                request_permissions,
                &options,
                &final_answer,
                &continuation,
                last_completed_tool.is_some(),
            );
            let estimated_tokens = context_tokens_in_use(
                registry,
                &conversation,
                client.provider(),
                &request_options.tools,
                &request_additions,
            ); // `autoCompactIfNeeded`'s decision (`autoCompact.ts:241-285`): the
            // recursion guards, the reactive-only / context-collapse
            // suppressions, the threshold compare and the circuit breaker all
            // live in `compact`. This build is the external one, so every
            // build-time/gate value takes its `Default` (off).
            let auto_compact_decision = compact::auto_compact_decision(
                &compact::AutoCompactInputs {
                    token_count: estimated_tokens,
                    // Snip compaction is a legacy stub (`snipCompact.ts`), so
                    // there is no freed-token delta to subtract.
                    snip_tokens_freed: 0,
                    auto_compact_threshold: compact::auto_compact_threshold_for_process(
                        &client.model(),
                    ),
                    auto_compact_enabled,
                    query_source: Some("repl_main_thread"),
                    gates: compact::CompactFeatureGates::default(),
                },
                Some(&auto_compact_tracking),
                // `is_auto_compact_enabled_for_process` already folds
                // `DISABLE_COMPACT` / `DISABLE_AUTO_COMPACT` in, so the
                // separate early return has nothing left to add here.
                false,
            );
            if auto_compact_decision.should_compact() {
                match try_auto_compact_in_turn(
                    client,
                    messages,
                    state,
                    registry,
                    &mut conversation,
                    &mut prior_history_len,
                    estimated_tokens.max(0) as u64,
                    cancel,
                ) {
                    Ok(true) => {
                        auto_compact_tracking.record_auto_compact_success(api::new_uuid());
                        registry.last_input_tokens = None;
                        // A compaction rewrote the history, so the usage this
                        // tracked is no longer the context's shape.
                        registry.last_usage = None;
                        registry.last_request_overhead_tokens = None;
                        let carried = state
                            .session
                            .as_ref()
                            .map(tool_discovery::session_discovered)
                            .unwrap_or_default();
                        (request_options, request_additions) = request_plan_for_turn(
                            &registry.definitions,
                            &registry.deferred_tools,
                            &conversation,
                            &carried,
                            registry.search_enabled,
                            request_permissions,
                            &options,
                            &final_answer,
                            &continuation,
                            last_completed_tool.is_some(),
                        );
                    }
                    Ok(false) => {}
                    Err(_) => {
                        auto_compact_tracking.record_auto_compact_failure();
                    }
                }
            }
            let mut metadata = output_metadata(state, None);
            // PROTO-011: legacy forwards the provider's full API message, whose
            // `model` is the resolved model the request was made with. The
            // writer has the turn's id/usage/stop_reason but not this, so the
            // loop supplies it and refreshes it after a fallback may have
            // switched the client.
            metadata.model = Some(client.model());
            // Persist the generating configuration on the session itself, not
            // just the output frame: `--resume` reads it back so the next
            // process continues on the same model/effort/thinking instead of
            // re-resolving from settings and env. The output `metadata` is a
            // transient per-turn value; the session metadata is the durable
            // copy. See [`apply_resumed_runtime_configuration`].
            if let Some(session) = state.session.as_mut() {
                session.metadata.model = Some(client.model());
                session.metadata.effort_level = persisted_effort_level(&registry.effort, session.metadata.effort_level.as_deref());
                session.metadata.thinking_mode = registry.thinking_mode.clone();
                session.metadata.thinking_budget_tokens = registry.thinking_budget_tokens;
            }
            options = request_options;
            let mut request_history =
                tool_discovery::request_history(&conversation, registry.search_enabled);
            request_history.extend_from_slice(&request_additions);
            // `applyToolResultBudget(messagesForQuery, contentReplacementState,
            // …, new Set(options.tools.filter(t =>
            // !Number.isFinite(t.maxResultSizeChars)).map(t => t.name))`
            // (`src/query.ts:369-397`). Legacy runs this on the COPY it later
            // sends, before microcompact. This port applies it at request
            // assembly, after the loop's time-based microcompact pass; the two
            // compose because cached microcompact selects purely by
            // tool_use_id and never inspects content, and the default
            // time-based gate is OFF (`TIME_BASED_MC_CONFIG_DEFAULTS`), so
            // nothing can be cleared between the two points today. It runs
            // before `registry.request_history` prepends the system/context
            // turns, matching legacy's place before API normalization.
            // `request_history` is this port's request copy: the stored
            // transcript above is never mutated. The skip set is built from
            // the tools actually advertised this round, so a result whose tool
            // is not offered cannot be skipped.
            // No-op when `tengu_hawthorn_steeple` is off (the legacy default).
            let advertised: Vec<&str> = options
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            let skip = tools::tool_result_budget::skip_tool_names(&advertised);
            let budget_report = registry.budget.apply_to(&mut request_history, &skip);
            // `query.ts:369-397` passes `recordContentReplacement` as the
            // budget's transcript callback for session-backed threads; the
            // decisions are what resumes reconstruct from. Legacy does not
            // await the write, so a failure must not fail the turn.
            if !budget_report.newly_replaced.is_empty() {
                state.record_content_replacements(&budget_report.newly_replaced);
            }
            if client.provider().is_anthropic_messages()
                && let Some(session) = &state.session
            {
                request_history = session.resume_wire_history(request_history, prior_history_len);
            }
            request_history = registry.request_history_with_tools(&request_history, &options.tools);
            if registry.search_enabled {
                tool_discovery::insert_catalog(
                    &mut request_history,
                    &registry.search_pool,
                    client.provider(),
                );
            }
            // ---- streaming tool executor ----------------------------------
            // Created BEFORE the request, not after the turn: the transport now
            // emits each completed `tool_use` block at `content_block_stop` —
            // the boundary where legacy yields its assistant message and
            // `query.ts:840-849` calls `addTool` — so the failed stream attempt
            // has a real queue for the fallback to discard.
            let known_definitions: Vec<String> = registry
                .definitions
                .iter()
                .map(|definition| tools::canonical_tool_name(&definition.name).to_owned())
                .collect();
            let progress_throttle = std::sync::Arc::clone(&registry.progress);
            let mut executor =
                streaming_tool_executor::StreamingToolExecutor::<ToolWorkerAttachment>::new()
                    .with_preserved_started_results()
                    .with_progress_throttle(std::sync::Arc::clone(&progress_throttle))
                    .with_cancel({
                        let cancel = cancel.clone();
                        std::sync::Arc::new(move || cancel.is_cancelled())
                    });
            // Ids queued from streamed `ToolUse` events. The authoritative turn
            // is reconciled against this set once the request returns.
            let mut streamed_calls = std::collections::HashSet::new();
            if let Some(live) = &registry.live_controls {
                live.effort
                    .record_usage(registry.last_usage.as_ref(), registry.prompt_usage);
                live.effort
                    .begin_request(busy_effort_mirror(client, registry), &mut options);
            }
            let request_overhead_tokens = estimate_request_overhead_tokens(
                registry,
                &options.tools,
                &request_additions,
                client.provider(),
            );
            // Shared with the streaming transport so retries/fallback stop as
            // soon as this turn admits a safe call to its executor.
            let tool_admitted = std::sync::atomic::AtomicBool::new(false);
            let turn = if registry.stream {
                // Start this request's clock BEFORE the call. Without this the
                // streaming path never ran `begin_request`, so the footer kept
                // the previous turn's pinned rate and `request_started` stayed
                // stale — the exact "tok/s is wrong" symptom. The fallback
                // below emits it again for the replayed attempt.
                tty::report_turn_event(tty::TurnEvent::ProviderRequestStarted);
                let response = client.stream_rich_with_tool_admission(
                    &request_history,
                    &options,
                    cancel,
                    &tool_admitted,
                    |event| {
                        // A fallback is only allowed before any safe call has
                        // entered the executor. In that case, discard queued
                        // calls from the failed attempt before processing the
                        // fallback response.
                        if matches!(&event, api::RichEvent::StreamingFallback) {
                            tty::report_turn_event(tty::TurnEvent::ProviderRequestStarted);
                            executor.discard();
                            executor = streaming_tool_executor::StreamingToolExecutor::<
                                ToolWorkerAttachment,
                            >::new()
                            .with_preserved_started_results()
                            .with_progress_throttle(std::sync::Arc::clone(&progress_throttle))
                            .with_cancel({
                                let cancel = cancel.clone();
                                std::sync::Arc::new(move || cancel.is_cancelled())
                            });
                            streamed_calls.clear();
                            return;
                        }

                        // Queue a completed `tool_use` block as it streams, the way
                        // legacy's `query.ts:840-849` feeds `addTool` from the
                        // assistant message yielded at `content_block_stop`.
                        if let api::RichEvent::ToolUse(call) = &event {
                            if !final_answer.allows_call(&call.name, &options) {
                                // A valid sibling may already have started.
                                // Route this batch rejection through the same
                                // settlement path as a failed provider stream.
                                event_error.get_or_insert_with(|| anyhow::anyhow!(
                                    "The provider requested another tool while preparing the final answer."
                                ));
                                return;
                            }
                            let known = known_definitions.iter().any(|name| {
                                name.as_str() == tools::canonical_tool_name(&call.name)
                            });
                            let spec = if known {
                                streaming_tool_executor::ToolSpec::known_call_with_input(&call.name, &call.input)
                            } else {
                                streaming_tool_executor::ToolSpec::unknown()
                            };
                            executor.add_tool(call.clone(), spec);
                            streamed_calls.insert(call.id.clone());
                            // Legacy's `addTool` calls `processQueue()` itself
                            // (`StreamingToolExecutor.ts:121-123`), so a
                            // concurrency-safe call starts while the rest of the
                            // turn is still arriving. Drive the safe-only pump
                            // here: a queued exclusive call stops it and waits for
                            // the authoritative turn, preserving both exclusivity
                            // and arrival order.
                            if event_error.is_none() {
                                loop {
                                    for progress in executor.take_pending_progress() {
                                        if let Err(error) = tx.emit_tool_progress(
                                            &progress.to_frame(),
                                            output_metadata(state, Some(&progress.tool_use_id)),
                                        ) {
                                            event_error = Some(error);
                                            break;
                                        }
                                    }
                                    if event_error.is_some() {
                                        break;
                                    }
                                    let Some(start) = executor.start_ready_safe() else {
                                        break;
                                    };
                                    // `run_executor_start` can execute a
                                    // PreToolUse hook before the worker starts.
                                    // Hooks may have side effects too, so close
                                    // the replay window before calling it.
                                    tool_admitted.store(
                                        true,
                                        std::sync::atomic::Ordering::Release,
                                    );
                                    if let Err(error) = run_executor_start(
                                        client,
                                        start,
                                        registry,
                                        state,
                                        permissions,
                                        cancel,
                                        sdk_permission,
                                        &mut tx,
                                        &mut executor,
                                    ) {
                                        event_error = Some(error);
                                        break;
                                    }
                                }
                            }
                        }
                        if matches!(
                            &event,
                            api::RichEvent::Error(_) | api::RichEvent::Complete(_)
                        ) {
                            // Emit the assistant only after turn status/schema validation;
                            // the outer loop owns the sole terminal result/error.
                            return;
                        }
                        // Paint the streaming answer in the TUI's live band. No-op unless
                        // the band is armed, which only happens inside `run_tui`, so `-p`,
                        // piped stdout and stream-json runs write zero bytes here.
                        if let api::RichEvent::Text(ref delta) = event {
                            tty::report_turn_event(tty::TurnEvent::AssistantText(delta.clone()));
                        } else if let api::RichEvent::Reasoning(ref delta) = event {
                            // Thinking text streams to the band too, as its own kind:
                            // `LiveBand::push` drops the previous kind's buffer on a kind
                            // change, so the answer takes the band over instead of
                            // interleaving two voices into one guttered run. Reasoning
                            // reaches here because `providers.rs:1699` emits it -- this
                            // arm was the only missing link, and without it lane R's
                            // `TurnEvent::ReasoningText` had no constructor.
                            tty::report_turn_event(tty::TurnEvent::ReasoningText(delta.clone()));
                        } else if let api::RichEvent::Usage(ref value) = event {
                            tty::report_turn_event(tty::TurnEvent::Usage(value.clone()));
                        }
                        if event_error.is_none() {
                            if let Err(error) = tx.emit_event(&event, metadata.clone()) {
                                event_error = Some(error);
                            }
                        }
                    },
                );
                match (response, event_error) {
                    (Err(provider), Some(output)) => {
                        let message = format!("{provider:#}; stream-json stdout write failed: {output:#}");
                        // Keep protocol error identity through an output failure:
                        // the recovery path must still settle already-started tools.
                        Err(provider.context(message))
                    }
                    (Err(provider), None) => Err(provider),
                    (Ok(_), Some(output)) => Err(output),
                    (Ok(turn), None) => Ok(turn),
                }
            } else if tty::stream_band_live() {
                tty::report_turn_event(tty::TurnEvent::ProviderRequestStarted);
                client.send_rich_observing(
                    &request_history,
                    &options,
                    cancel,
                    |event| match event {
                        api::RichEvent::StreamingFallback => {
                            tty::report_turn_event(tty::TurnEvent::ProviderRequestStarted);
                        }
                        api::RichEvent::Text(delta) => {
                            tty::report_turn_event(tty::TurnEvent::AssistantText(delta));
                        }
                        api::RichEvent::Reasoning(delta) => {
                            tty::report_turn_event(tty::TurnEvent::ReasoningText(delta));
                        }
                        api::RichEvent::Usage(value) => {
                            tty::report_turn_event(tty::TurnEvent::Usage(value))
                        }
                        _ => {}
                    },
                )
            } else {
                client.send_rich(&request_history, &options, cancel)
            };
            let turn = match turn {
                Ok(turn) => turn,
                Err(error) => {
                    let invalid_tool_arguments = api::InvalidProviderToolArguments::is(&error);
                    let admitted_tool_batch = tool_admitted
                        .load(std::sync::atomic::Ordering::Acquire);
                    if invalid_tool_arguments || admitted_tool_batch {
                        // A completed safe sibling may already have run before
                        // a later block fails validation. Never retry this batch
                        // or discard its evidence. Stop only queued calls and
                        // wait for the real completions of running workers.
                        let calls = executor.calls();
                        let not_executed_reason = if invalid_tool_arguments {
                            "not executed: provider supplied invalid tool arguments"
                        } else {
                            "not executed: provider stream failed after a tool was admitted"
                        };
                        executor.stop_queued(not_executed_reason);
                        let mut saved_results = Vec::new();
                        let mut wire_results = Vec::new();
                        let mut meta_notes = Vec::new();
                        loop {
                            match executor.next_action() {
                                streaming_tool_executor::ExecutorAction::Update(
                                    streaming_tool_executor::ExecutorMessage::Result { result, attachment },
                                ) => {
                                    let mut created_file = None;
                                    if let Some(attachment) = attachment {
                                        created_file = attachment.created_file;
                                        if let Some(fork) = attachment.fork.as_ref() {
                                            registry.local.merge_from(fork);
                                        }
                                        meta_notes.extend(attachment.meta_notes);
                                        if let Some(change) = attachment.worktree_change {
                                            apply_worktree_change(state, change);
                                        }
                                    }
                                    let mut entry = tty::TranscriptEntry::tool_result_for(
                                        &result.content, result.is_error,
                                    ).with_id(&result.id);
                                    entry.created_file = created_file;
                                    tty::record_transcript(entry);
                                    if let Some(names) = registry.references.remove(&result.id) {
                                        wire_results.push(serde_json::json!({
                                            "type":"tool_result", "tool_use_id":result.id,
                                            "content":names.iter().map(|name| serde_json::json!({
                                                "type":"tool_reference", "tool_name":name,
                                            })).collect::<Vec<_>>(),
                                        }));
                                        saved_results.push(api::ContentBlock::ToolReferences { id: result.id, names });
                                    } else {
                                        wire_results.push(result.anthropic_block());
                                        saved_results.push(api::ContentBlock::ToolResult(result));
                                    }
                                }
                                streaming_tool_executor::ExecutorAction::Update(
                                    streaming_tool_executor::ExecutorMessage::Progress(_),
                                ) | streaming_tool_executor::ExecutorAction::Wait => {}
                                streaming_tool_executor::ExecutorAction::Done => break,
                                streaming_tool_executor::ExecutorAction::Start(_) => {
                                    unreachable!("a stopped provider batch cannot admit new calls")
                                }
                            }
                        }
                        if !calls.is_empty() {
                            conversation.push(RichMessage {
                                role: "assistant".into(),
                                content: calls.iter().cloned().map(api::ContentBlock::ToolUse).collect(),
                                is_meta: None,
                            });
                            conversation.push(RichMessage {
                                role: "user".into(), content: saved_results, is_meta: None,
                            });
                            for blocks in meta_notes {
                                conversation.push(RichMessage::meta_blocks(blocks));
                            }
                            let diagnostic = if invalid_tool_arguments {
                                "The provider supplied invalid tool arguments. The valid calls above were settled; the invalid call was not executed and the request was not retried."
                            } else {
                                "The provider stream failed after a tool was admitted. Started tools were settled, queued calls were not executed, and the request was not retried."
                            };
                            conversation.push(RichMessage {
                                role: "assistant".into(),
                                content: vec![api::ContentBlock::Text(diagnostic.into())],
                                is_meta: None,
                            });
                            let mut settled_messages = messages.clone();
                            settled_messages.push(Message::assistant(diagnostic.into()));
                            // Journal before fallible output or hooks. A broken
                            // stdout cannot erase an already completed action.
                            let recovered = session::deserialize_messages_for_resume(&settled_messages, &conversation);
                            if let Err(save_error) = state.update_with_provider(
                                &recovered.messages, &recovered.rich_history,
                                Some(client.api_format()), registry.last_usage.clone(), registry.prompt_usage,
                            ) {
                                return Err(error.context(format!("could not save settled tool results: {save_error:#}")));
                            }
                            *messages = recovered.messages;
                            *rollback_len = messages.len();
                            registry.history = recovered.rich_history;
                            // This batch is already durable; the generic error
                            // tail must not truncate it to an older round.
                            last_completed_tool = None;
                            if registry.stream {
                                let emit = (|| -> Result<()> {
                                    tx.emit_message(&StructuredMessage::Assistant {
                                        content: calls.iter().map(|call| serde_json::json!({
                                            "type":"tool_use", "id":call.id, "name":call.name, "input":call.input,
                                        })).collect(),
                                        metadata: metadata.clone(),
                                    })?;
                                    tx.emit_message(&StructuredMessage::User {
                                        content: wire_results, metadata: output_metadata(state, None),
                                    })
                                })();
                                if let Err(output) = emit {
                                    return Err(error.context(format!("settled tool evidence output failed: {output:#}")));
                                }
                            }
                        }
                        return Err(error);
                    }
                    if let Some(ptl) = error
                        .downcast_ref::<api::ProviderError>()
                        .and_then(api::ProviderError::prompt_too_long)
                    {
                        let action = compact::prompt_too_long_action(
                            Some(&ptl),
                            reactive_compact.is_attempted(),
                            cancel.is_cancelled(),
                            compact::is_auto_compact_enabled_for_process(),
                            Some("repl_main_thread"),
                        );
                        if action == compact::PromptTooLongAction::CompactAndRetry
                            && reactive_compact.try_begin()
                        {
                            let _ = ptl.token_gap;
                            let pre_tokens = ptl.counts.actual_tokens.map_or_else(
                                || estimate_request_history_tokens(&request_history).max(0) as u64,
                                |tokens| tokens,
                            );
                            if try_auto_compact_in_turn(
                                client,
                                messages,
                                state,
                                registry,
                                &mut conversation,
                                &mut prior_history_len,
                                pre_tokens,
                                cancel,
                            )
                            .unwrap_or(false)
                            {
                                // `query.ts:1155` — the reactive transition
                                // sets `autoCompactTracking: undefined`, unlike
                                // the proactive path which records a compacted
                                // chain. The next proactive decision must not
                                // treat this as a recompaction in the chain.
                                auto_compact_tracking = compact::AutoCompactTracking::default();
                                turn_index = turn_index.saturating_sub(1);
                                registry.last_input_tokens = None;
                                registry.last_usage = None;
                                registry.last_request_overhead_tokens = None;
                                continue;
                            }
                        }
                    }
                    // Model fallback (`query.ts:894-949`): the counted third
                    // consecutive 529 with `--fallback-model` throws
                    // `FallbackTriggeredError`; legacy swaps the model, emits
                    // the `Switched to …` warning and re-issues ONCE. Rust
                    // carries the switch on the `ProviderError` downcast.
                    if let Some(switch) = error
                        .downcast_ref::<api::ProviderError>()
                        .and_then(api::ProviderError::model_fallback)
                        .cloned()
                    {
                        if !has_attempted_model_fallback {
                            has_attempted_model_fallback = true;
                            registry
                                .fallback_policy
                                .as_ref()
                                .context("No fallback model is configured for this session")?
                                .check_switch(client, &switch.fallback_model)?;
                            client.set_model(switch.fallback_model.clone())?;
                            client.warm_deployment_limits(&client.model());
                            tty::report_turn_event(tty::TurnEvent::ProviderModel(
                                switch.fallback_model.clone(),
                            ));
                            registry.refresh_prompt_model(client);
                            registry.sync_model_hooks(client);
                            let notice = api::render_model_fallback_notice(&switch);
                            tty::report_turn_event(tty::TurnEvent::SystemNotice(notice.clone()));
                            tty::record_transcript(tty::TranscriptEntry::system(notice.clone()));
                            tx.emit_message(&StructuredMessage::SystemInformational {
                                content: notice,
                                level: "warning".to_owned(),
                                metadata: output_metadata(state, None),
                            })?;
                            turn_index = turn_index.saturating_sub(1);
                            continue;
                        }
                    }
                    return Err(error);
                }
            };
            let mut turn = turn;
            if let Some(usage) = &turn.usage {
                tty::report_turn_event(tty::TurnEvent::Usage(usage.clone()));
            }
            prompt_usage.record(turn.usage.as_ref());
            registry.prompt_usage = prompt_usage;
            if let Some(live) = &registry.live_controls {
                live.effort
                    .record_usage(turn.usage.as_ref(), registry.prompt_usage);
            }
            registry.sync_model_hooks(client);
            // A 529/model fallback can swap the client mid-turn; legacy's
            // assistant message reports the model the API actually answered
            // with, so take the resolved name at emit time.
            metadata.model = Some(client.model());
            // Same durable copy as the pre-request write above: a fallback may
            // have swapped the client, so the model reported here is the one
            // that actually answered, and it is what a later resume must
            // restore.
            if let Some(session) = state.session.as_mut() {
                session.metadata.model = Some(client.model());
                session.metadata.effort_level = persisted_effort_level(&registry.effort, session.metadata.effort_level.as_deref());
                session.metadata.thinking_mode = registry.thinking_mode.clone();
                session.metadata.thinking_budget_tokens = registry.thinking_budget_tokens;
            }
            // Legacy's `lastStopReason` moves with every message the provider
            // reports (`QueryEngine.ts:765-766` off the assistant message,
            // `:806-807` off the `message_delta`) and **every** terminal
            // envelope prints it: success `:1143`, budget `:988`, structured
            // retries `:1031`. `result.stop_reason` is required by
            // `SDKResultSuccessSchema` (`coreSchemas.ts:1416`) and
            // `SDKResultErrorSchema` (`:1441`), so the transaction is told here
            // — before any path can finish — rather than only from its own
            // `record_turn` on `finish_success` (`output.rs:1071`). The inner
            // `Option` keeps legacy's literal `stop_reason: null` for a turn
            // that reported none.
            tx.stats_mut().stop_reason = Some(turn.stop_reason.clone());
            // Record the provider assistant id for every call before the
            // executor can start them; grouping reads this map at render time.
            for call in &turn.tool_calls {
                tty::note_tool_message_id(&call.id, turn.message_id.as_deref());
            }
            // Legacy withholds an output-limit stop instead of failing the run
            // (`src/query.ts:820-822`, `:1185-1256`). The cut response's blocks
            // are kept as ordinary assistant content, so:
            //
            // * with a complete batch of tool calls, the tools run and the loop continues
            //   (`needsFollowUp`, `:832-834`) — the withheld error never
            //   surfaces;
            // * without, the partial answer plus a meta resume message are
            //   appended and the request is re-sent, at most
            //   MAX_OUTPUT_TOKENS_RECOVERY_LIMIT times, after which the withheld
            //   error is the result.
            //
            // The `tengu_otk_slot_v1` escalation retry at 64k (`:1188-1221`) only
            // runs when the 8k cap is on, which is GrowthBook-default off (see
            // `compact::model_max_output_tokens`), so it is not modelled.
            if let Some(resume) = turn.status.output_limit_recovery() {
                if turn.tool_calls.is_empty()
                    && output_limit_recoveries >= MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                {
                    bail!(
                        turn.status
                            .exhausted_recovery_message(client.output_token_limit(&options))
                    );
                }
                if turn.status == TurnStatus::TruncatedToolBatch && tty::stream_band_live() {
                    let notice = format!(
                        "{} Retrying ({}/{}).",
                        api::TRUNCATED_TOOL_BATCH,
                        output_limit_recoveries + 1,
                        MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                    );
                    tty::report_turn_event(tty::TurnEvent::SystemNotice(notice.clone()));
                    tty::record_transcript(tty::TranscriptEntry::system(notice));
                }
                if turn.tool_calls.is_empty() {
                    output_limit_recoveries += 1;
                    continuation.retain_cut(&turn, resume);
                    registry.last_input_tokens = input_tokens_from_usage(turn.usage.as_ref());
                    registry.last_usage = turn.usage.clone();
                    registry.last_request_overhead_tokens =
                        usage_has_input_tokens(turn.usage.as_ref())
                            .then_some(request_overhead_tokens);
                    // A recovery transition carries `turnCount` over unchanged
                    // (`src/query.ts:1231-1244`), so it must not spend a
                    // `--max-turns` slot — the same undo the reactive-compact
                    // retry above performs.
                    turn_index = turn_index.saturating_sub(1);
                    continue;
                }
                turn.status = TurnStatus::Completed;
            }
            // Output-limit recovery has first claim on the cut turn. Only a
            // completed turn that still produced no visible answer reaches the
            // reasoning-only recovery; otherwise a max-token stop would be
            // converted into a stripped-tool final-answer request and the
            // partial work would never be continued.
            if final_answer.observe(&turn, &options, continuation.awaiting_fragment())? {
                if let Some(history) = final_answer.take_anthropic_recovery_history(
                    &turn, &options, last_completed_tool.is_some(), continuation.awaiting_fragment(),
                ) {
                    conversation.extend(history);
                    registry.history = conversation.clone();
                    state.update_with_provider(
                        messages,
                        &conversation,
                        Some(client.api_format()),
                        turn.usage.clone(),
                        registry.prompt_usage,
                    ).context("could not persist the Anthropic reasoning recovery boundary")?;
                } else {
                    continuation.retain_native(&turn);
                }
                registry.last_input_tokens = input_tokens_from_usage(turn.usage.as_ref());
                registry.last_usage = turn.usage.clone();
                registry.last_request_overhead_tokens =
                    usage_has_input_tokens(turn.usage.as_ref()).then_some(request_overhead_tokens);
                turn_index = turn_index.saturating_sub(1);
                continue;
            }
            // Legacy turns a provider failure into an assistant `api_error`
            // message whose content is `${API_ERROR_MESSAGE_PREFIX}:
            // ${formatAPIError(error)}` (`src/services/api/errors.ts:926-939`),
            // and the print surface reports that message through the **success**
            // envelope with `is_error: true` (`QueryEngine.ts:1124-1139`,
            // `:1135-1155`): never `error_during_execution` with the fixed
            // `Execution error` sentence, and `result` always carries the api
            // error text — which is why text mode must print that text and a
            // json/stream-json consumer must find it under `result`.
            //
            // The text-mode line and `result` land through the ordinary final
            // result writer (the api error text is the answer). `is_error: true`
            // needs an envelope-writer field this port does not have yet: see
            // the output.rs patch in this lane's report
            // (`result_envelope` hardcodes `"is_error": false`).
            let api_error_text = api_error_answer(&turn);
            if let Some(text) = api_error_text {
                // Legacy's api_error message is the turn's only content block,
                // and it carries no tool calls, so the terminal turn is the
                // plain "answer" the result writer reports.
                turn.status = TurnStatus::Completed;
                turn.content = vec![api::ContentBlock::Text(text.clone())];
                turn.tool_calls.clear();
                registry.last_input_tokens = input_tokens_from_usage(turn.usage.as_ref());
                registry.last_usage = turn.usage.clone();
                registry.last_request_overhead_tokens =
                    usage_has_input_tokens(turn.usage.as_ref()).then_some(request_overhead_tokens);
                conversation.push(turn.assistant_message());
                messages.push(Message::assistant(text));
                let history = session::reconcile_rich_history(messages, &conversation);
                if let Err(error) = state.update_with_provider(
                    messages,
                    &history,
                    Some(client.api_format()),
                    registry.last_usage.clone(),
                    registry.prompt_usage,
                ) {
                    messages.pop();
                    return Err(error);
                }
                registry.history = history;
                tty::report_turn_event(tty::TurnEvent::TurnFinished);
                tx.finish_success(&turn)?;
                return Ok(());
            }
            if tty::stream_band_live() {
                for block in &turn.content {
                    if let api::ContentBlock::ResponsesReasoning(item) = block {
                        tty::record_transcript(tty::TranscriptEntry::thinking(item.summary_text()));
                    }
                    if let api::ContentBlock::Reasoning(text)
                    | api::ContentBlock::Thinking { thinking: text, .. } = block
                    {
                        tty::record_transcript(tty::TranscriptEntry::thinking(text.clone()));
                    }
                }
            }
            registry.last_input_tokens = input_tokens_from_usage(turn.usage.as_ref());
            registry.last_usage = turn.usage.clone();
            registry.last_request_overhead_tokens =
                usage_has_input_tokens(turn.usage.as_ref()).then_some(request_overhead_tokens);
            // `src/query.ts:1001-1008` — the post-sampling hook point. The
            // assistant turn exists and its usage is recorded, but no tool has
            // run and the message is not yet committed to the transcript: the
            // exact shape legacy hands `executePostSamplingHooks`
            // (`[...messagesForQuery, ...assistantMessages]`). Advisory only;
            // `maybe_run_session_memory` owns the gate and never fails a turn.
            maybe_run_session_memory(registry, state, &conversation, &turn);
            if turn.tool_calls.is_empty() {
                // Verification gate: never finish a prompt on unverified
                // edits without one explicit reminder round. Bounded by
                // `verification_reminded` (and the loop's max-turns guard):
                // if the model still finishes without verifying after the
                // reminder, its answer stands and the gate stays silent.
                if unverified_edits && !verification_reminded {
                    verification_reminded = true;
                    if registry.stream {
                        tx.emit_turn(&turn, metadata.clone())?;
                    }
                    conversation.push(turn.assistant_message());
                    conversation.push(RichMessage::meta_user(
                        "You edited files this turn but have not verified the edits since the last change (no test run, build, or LSP diagnostics check followed them). Before reporting completion, verify: run the relevant tests/build for the touched code, or check diagnostics. If verification is impossible here, say so explicitly in your final answer.",
                    ));
                    continue;
                }
                if turn.status == TurnStatus::Completed {
                    continuation.finish(&mut turn);
                }
                writer.validate_completed_turn(&turn)?;
                let answer = turn.text();
                if registry.stream {
                    tx.emit_turn(&turn, metadata.clone())?;
                }
                conversation.push(turn.assistant_message());
                messages.push(Message::assistant(answer.clone()));
                let history = session::reconcile_rich_history(messages, &conversation);
                if let Err(error) = state.update_with_provider(
                    messages,
                    &history,
                    Some(client.api_format()),
                    registry.last_usage.clone(),
                    registry.prompt_usage,
                ) {
                    messages.pop();
                    return Err(error);
                }
                registry.history = history;
                // Legacy's spend cap runs at the TAIL of each consumer iteration
                // (`QueryEngine.ts:971-1002`), i.e. AFTER the assistant message has
                // been yielded and AFTER that message's usage was added to the cost
                // total (`claude.ts:2390`, at `message_delta`). So a final answer
                // that crosses the cap still appears on a `stream-json` stream, and
                // the run ends with `error_max_budget_usd` rather than `success` —
                // which is why this sits after `emit_turn` above and before
                // `finish_success` here, not at the top of the loop. In text mode the
                // cap replaces the answer on stdout, exactly as legacy's `print.ts`
                // subtype switch does.
                if let Some(message) = max_budget_usd_failure(registry) {
                    bail!("{message}");
                }
                // Hand the band's rows back to scrollback before the final answer
                // is printed, so the answer is shown once. Reported here rather
                // than from the guard's Drop because an erase is only sound while
                // nothing else has written since the paint.
                tty::report_turn_event(tty::TurnEvent::TurnFinished);
                tx.finish_success(&turn)?;
                return Ok(());
            }
            let batch_validation_error = if turn
                .tool_calls
                .iter()
                .any(|call| call.name == "StructuredOutput")
                && (turn.tool_calls.len() != 1 || registry.schema.is_none())
            {
                Some(anyhow::anyhow!("StructuredOutput must be the sole call under --json-schema"))
            } else {
                None
            };
            let mut ids = HashSet::new();
            for (index, call) in turn.tool_calls.iter_mut().enumerate() {
                if call.name.is_empty() {
                    bail!("invalid or duplicate model tool call id/name");
                }
                if call.id.is_empty() || !ids.insert(call.id.clone()) {
                    // Repair instead of aborting the turn: a duplicate or
                    // empty id is a provider glitch the model can recover
                    // from in the next round, while bailing here discards
                    // every other tool call in the batch. The synthesized
                    // id is unique within the turn (guarded by `ids`), and
                    // pairing repair downstream still validates the result.
                    let repaired = format!("repaired_{index}_{}", ids.len());
                    call.id = repaired.clone();
                    ids.insert(repaired);
                }
                // An unavailable tool name is NOT a run error: legacy emits the
                // tool_result (the verbatim tool_use_error text) and continues
                // (`toolExecution.ts:401`); tool_loop's denial path renders it.
            }
            let mut results = Vec::new();
            let tool_message = continuation.tool_message(&turn);
            let mut tool_event = std::borrow::Cow::Borrowed(&turn);
            if registry.stream
                && continuation.is_active()
                && turn
                    .content
                    .iter()
                    .any(|block| matches!(block, api::ContentBlock::Text(_)))
            {
                // The final answer carries this text. The tool event retains
                // the original calls, reasoning and usage while it is in flight.
                tool_event
                    .to_mut()
                    .content
                    .retain(|block| !matches!(block, api::ContentBlock::Text(_)));
            }
            if let Some(raw) = &registry.schema {
                if turn.tool_calls.len() == 1 && turn.tool_calls[0].name == "StructuredOutput" {
                    let call = &turn.tool_calls[0];
                    let schema = output::OutputSchema::parse(raw)?;
                    if permissions.decide_call(call, &PermissionContext::default())
                        != permissions::PermissionDecision::Allow
                    {
                        bail!("StructuredOutput denied by permission policy");
                    }
                    let value = match schema.validate_tool_call(call) {
                        Ok(value) => value,
                        Err(error) => {
                            if registry.stream {
                                tx.emit_turn(&tool_event, metadata.clone())?;
                            }
                            conversation.push(tool_message);
                            // Legacy's retry counter has no output-format gate
                            // (`QueryEngine.ts:1005-1047` counts the synthetic
                            // tool's calls on the message stream itself): a
                            // schema-violating `StructuredOutput` always gets its
                            // `is_error` tool_result fed back and the request is
                            // re-issued, so `json`/`--output-format json` runs
                            // retry exactly like `stream-json` ones instead of
                            // aborting on the first violation.
                            let failure = ToolResult::failure(
                                &call.id,
                                format!("Structured output validation failed: {error}"),
                            );
                            if registry.stream {
                                tx.emit_message(&StructuredMessage::User {
                                    content: vec![failure.anthropic_block()],
                                    metadata: output_metadata(state, Some(&call.id)),
                                })?;
                            }
                            conversation.push(RichMessage::tool_results([failure]));
                            schema_retries += 1;
                            // Legacy's retry exhaustion message names the
                            // attempt budget (`QueryEngine.ts:1042-1044`:
                            // `Failed to provide valid structured output after
                            // ${maxRetries} attempts`). `FailureKind::
                            // legacy_error_entry` (`output.rs:197-202`) reads the
                            // number back off this message to build
                            // `result.errors[0]`, while the `-p` stdout sentence
                            // stays `print.ts:935-956`'s fixed
                            // "after maximum retries" wording.
                            if schema_retries >= max_schema_retries {
                                bail!("{}", structured_output_retry_exhausted(max_schema_retries));
                            }
                            continue;
                        }
                    };
                    let answer = serde_json::to_string(&value)?;
                    // Validate every final output block before any success commit.
                    schema.validate_tool_call(call)?;
                    if registry.stream {
                        tx.emit_turn(&tool_event, metadata.clone())?;
                    }
                    // Fourth position of the same tail-of-iteration check: this
                    // branch terminates the run through `finish_structured_tool`
                    // below and never reaches the tool-dispatch path, so without it
                    // a `--json-schema` run that crossed the cap on its last request
                    // would report `success`.
                    if let Some(message) = max_budget_usd_failure(registry) {
                        bail!("{message}");
                    }
                    conversation.push(tool_message);
                    messages.push(Message::assistant(answer));
                    let history = session::reconcile_rich_history(messages, &conversation);
                    if let Err(error) = state.update_with_provider(
                        messages,
                        &history,
                        Some(client.api_format()),
                        registry.last_usage.clone(),
                        registry.prompt_usage,
                    ) {
                        messages.pop();
                        return Err(error);
                    }
                    registry.history = history;
                    tx.finish_structured_tool(call, output_metadata(state, Some(&call.id)))?;
                    return Ok(());
                }
            }
            let mut settlement_error = batch_validation_error;
            if registry.stream {
                if let Err(error) = tx.emit_turn(&tool_event, metadata.clone()) {
                    settlement_error.get_or_insert(error);
                }
            }
            // The same tail-of-iteration check, on the branch that keeps going:
            // legacy's consumer sees the assistant message (with its `tool_use`
            // blocks) and runs the budget test at the END of that iteration — so a
            // batch the model asked for is NOT dispatched once the cap is reached.
            // That ordering matters for a spend cap specifically: checking only at
            // the top of the next turn would let the whole tool batch (and any
            // sub-agent it spawns) bill against a budget already spent.
            if let Some(message) = max_budget_usd_failure(registry) {
                settlement_error.get_or_insert_with(|| anyhow::anyhow!(message));
            }
            if settlement_error.is_some() {
                executor.stop_queued(
                    "not executed: tool batch stopped before dispatch",
                );
            }
            let mut skill_prompts = Vec::new();
            // The `Read` arms' `newMessages` for this batch, in call order:
            // the image coordinate note, PDF page images and a whole-document
            // PDF block. Pushed as SEPARATE `isMeta` user turns after the
            // tool-results message, which is where legacy puts them
            // (`toolExecution.ts:1566-1570`).
            let mut meta_notes: Vec<Vec<api::ContentBlock>> = Vec::new();
            // ---- streaming tool executor ----------------------------------
            // Blocks that were already queued while streaming are removed from
            // `streamed_calls`; the rest are added from the authoritative turn
            // (a non-streaming request, a wire without a block-stop boundary,
            // or the fallback turn after a discarded attempt). A leftover id
            // would mean the transport queued a call the turn does not carry,
            // which must never execute: its result could not be paired with
            // the assistant message.
            for call in &turn.tool_calls {
                if streamed_calls.remove(&call.id) {
                    continue;
                }
                // Legacy's `findToolByName` (`StreamingToolExecutor.ts:77`).
                // Aliases resolve the same way the permission layer resolves
                // them (`KillShell` -> `TaskStop`); an MCP public name is
                // carried verbatim.
                let known = registry.definitions.iter().any(|definition| {
                    tools::canonical_tool_name(&definition.name)
                        == tools::canonical_tool_name(&call.name)
                });
                let spec = if known {
                    streaming_tool_executor::ToolSpec::known_call_with_input(&call.name, &call.input)
                } else {
                    streaming_tool_executor::ToolSpec::unknown()
                };
                executor.add_tool(call.clone(), spec);
            }
            if !streamed_calls.is_empty() {
                let mut missing: Vec<&str> = streamed_calls.iter().map(String::as_str).collect();
                missing.sort_unstable();
                bail!(
                    "streamed tool_use blocks are missing from the completed turn: {}",
                    missing.join(", ")
                );
            }
            // Calls added from the completed turn must also stay unexecuted
            // when output or budget validation stopped this batch above.
            if settlement_error.is_some() {
                executor.stop_queued(
                    "not executed: tool batch stopped before dispatch",
                );
            }
            loop {
                if cancel.is_cancelled() && settlement_error.is_none() {
                    settlement_error = cancel.check().err();
                    // Preserve results from calls that crossed the execution
                    // boundary. Freeze queued work, ask active workers to stop,
                    // and drain their real completions before returning.
                    executor.cancel_and_preserve_started(
                        "not executed: request cancelled before tool execution",
                    );
                }
                match executor.next_action() {
                    streaming_tool_executor::ExecutorAction::Start(start) => {
                        if let Err(error) = run_executor_start(
                            client,
                            start,
                            registry,
                            state,
                            permissions,
                            cancel,
                            sdk_permission,
                            &mut tx,
                            &mut executor,
                        ) {
                            settlement_error.get_or_insert(error);
                            executor.cancel_and_preserve_started(
                                "not executed: tool dispatch failed",
                            );
                        }
                    }
                    streaming_tool_executor::ExecutorAction::Update(
                        streaming_tool_executor::ExecutorMessage::Progress(progress),
                    ) => {
                        if let Err(error) = tx.emit_tool_progress(
                            &progress.to_frame(),
                            output_metadata(state, Some(&progress.tool_use_id)),
                        ) {
                            settlement_error.get_or_insert(error);
                            executor.cancel_and_preserve_started(
                                "not executed: tool progress output failed",
                            );
                        }
                    }
                    streaming_tool_executor::ExecutorAction::Update(
                        streaming_tool_executor::ExecutorMessage::Result { result, attachment },
                    ) => {
                        // A worker's fork is folded in only now, when its result
                        // is actually yielded: legacy's executor can yield a
                        // later safe result before an earlier one, and a
                        // discarded batch must not touch the parent at all.
                        let mut created_file = None;
                        if let Some(attachment) = attachment {
                            created_file = attachment.created_file;
                            if let Some(fork) = attachment.fork.as_ref() {
                                registry.local.merge_from(fork);
                            }
                            meta_notes.extend(attachment.meta_notes);
                            if let Some(change) = attachment.worktree_change {
                                apply_worktree_change(state, change);
                            }
                        }
                        // Hooks and the transcript speak about the call the model
                        // made, not the hook-modified input.
                        let call = turn
                            .tool_calls
                            .iter()
                            .find(|call| call.id == result.id)
                            .with_context(|| {
                                format!("yielded result for unknown tool_use {}", result.id)
                            })?;
                        let mut entry =
                            tty::TranscriptEntry::tool_result_for(&result.content, result.is_error)
                                .with_id(&result.id);
                        entry.created_file = created_file;
                        tty::record_transcript(entry);
                        let event = if result.is_error {
                            HookEvent::PostToolUseFailure
                        } else {
                            HookEvent::PostToolUse
                        };
                        if settlement_error.is_none() && !cancel.is_cancelled() {
                            let post_result = run_tool_hook(
                                registry,
                                state,
                                cancel,
                                event,
                                call,
                                serde_json::json!({
                                    "content": result.content,
                                    "is_error": result.is_error
                                }),
                                &mut tx,
                            )
                            .and_then(|post| match post.outcome {
                                HookOutcome::Allow | HookOutcome::Diagnostic { .. } => Ok(()),
                                HookOutcome::Block { reason } => Err(anyhow::anyhow!(
                                    "post-tool hook blocked {}: {reason}",
                                    call.name
                                )),
                                HookOutcome::Modified { .. } => Err(anyhow::anyhow!(
                                    "post-tool hook cannot modify an already executed result"
                                )),
                            });
                            if let Err(error) = post_result {
                                settlement_error = Some(error);
                                executor.cancel_and_preserve_started(
                                    "not executed: post-tool hook failed",
                                );
                            }
                        }
                        // `registerSessionFileAccessHooks` (`sessionFileAccessHooks.ts:233`)
                        // is a PostToolUse callback over these five tools. Rust's
                        // command-hook runner cannot host an internal callback, so
                        // the same dispatcher runs here — after the result exists
                        // and after PostToolUse hooks, where legacy runs it. The
                        // events go to the same inert `logEvent` sink legacy
                        // reaches in this build (`telemetry::log_otel_event`,
                        // telemetry deliberately not installed; see `main.rs`'s
                        // `mod telemetry` note).
                        for access_event in session::session_file_access_events(
                            session::process_memory_detection_env(),
                            &call.name,
                            &call.input,
                            None,
                        ) {
                            crate::telemetry::log_otel_event(
                                access_event.name,
                                &access_event.metadata,
                            );
                        }
                        let reference_names = registry.references.remove(&result.id);
                        if registry.stream {
                            let wire = if let Some(names) = &reference_names {
                                serde_json::json!({"type":"tool_result","tool_use_id":result.id,"content":names.iter().map(|name| serde_json::json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()})
                            } else {
                                result.anthropic_block()
                            };
                            let mut metadata = output_metadata(state, None);
                            metadata.tool_use_result = tool_use_result_for(call, &result);
                            if let Err(error) = tx.emit_message(&StructuredMessage::User {
                                content: vec![wire],
                                metadata,
                            }) {
                                settlement_error.get_or_insert(error);
                                executor.cancel_and_preserve_started(
                                    "not executed: tool result output failed",
                                );
                            }
                        }
                        results.push(if let Some(names) = reference_names {
                            api::ContentBlock::ToolReferences {
                                id: result.id,
                                names,
                            }
                        } else {
                            api::ContentBlock::ToolResult(result)
                        });
                        if let Some(invocation) = registry.local.take_last_skill_invocation() {
                            skill_prompts.push(invocation.prompt);
                            // A skill run through the `Skill` tool carries the same grant
                            // semantics as a `/skill-name` slash command: legacy
                            // `SkillTool.ts:775-806` `contextModifier` unions its
                            // `allowed-tools` into `alwaysAllowRules.command`, so calls
                            // later in this agent loop inherit the grant too.
                            if !invocation.allowed_tools.is_empty() {
                                registry.merge_skill_grants(&invocation.allowed_tools);
                            }
                        }
                        // Legacy's `newMessages` again, from the image arm this time:
                        // `Read` of an image returns the `[Image: …]` coordinate note as
                        // a separate `isMeta` user message (`FileReadTool.ts:879-890`),
                        // which `toolExecution.ts:1566-1570` appends to the result list.
                        // Collected per call into the same batch-wide queue the skill
                        // prompt uses, so the ordering below is the single place that
                        // decides where the note lands.
                        // A fork's notes rode in with the result; the inline arm already
                        // drained the parent's queue into the same attachment.
                    }
                    streaming_tool_executor::ExecutorAction::Wait => {
                        // A worker is still running. `next_action` already
                        // blocked for one slice; the loop top re-checks cancel.
                        continue;
                    }
                    streaming_tool_executor::ExecutorAction::Done => break,
                }
            }
            if settlement_error.is_none() && cancel.is_cancelled() {
                settlement_error = cancel.check().err();
            }
            conversation.push(tool_message);
            last_completed_tool = turn.tool_calls.last().map(|call| call.id.clone());
            conversation.push(RichMessage {
                role: "user".into(),
                content: results,
                is_meta: None,
            });
            let result_message_index = conversation.len() - 1;
            // Verification-gate bookkeeping over this batch's real results,
            // in execution order: an edit arms the gate, a later verify
            // tool in the same or a following batch disarms it. Failed
            // results neither arm nor disarm (an errored Edit changed
            // nothing; an errored test run proved nothing).
            for block in &conversation[result_message_index].content {
                let api::ContentBlock::ToolResult(result) = block else {
                    continue;
                };
                if result.is_error {
                    continue;
                }
                let Some(call) = turn
                    .tool_calls
                    .iter()
                    .find(|call| call.id == result.id)
                else {
                    continue;
                };
                match tools::canonical_tool_name(&call.name) {
                    "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
                        unverified_edits = true;
                    }
                    "Bash" | "PowerShell" | "LSP" => {
                        unverified_edits = false;
                    }
                    _ => {}
                }
            }
            // Pair every side effect with its result before fallible enrichment
            // (lazy instruction loading, queued attachments, or hooks) can
            // return. The outer recovery path persists this completed prefix.
            if let Some(error) = settlement_error.take() {
                return Err(error);
            }
            // Drain the lazy (Read-triggered) instructions queued during this
            // tool batch and append them to the SAME user message, so the model
            // sees them immediately after the tool results — legacy runs
            // getAttachments after tool execution, and `request_history` smooshes
            // them into one turn. Dedup is internal to the loader (it marks each
            // path loaded on the workspace), so this is idempotent per session.
            if let Some(batch) = instruction_context::load_workspace_batch(
                registry.lazy_settings.as_ref(),
                registry.local.workspace_mut(),
                &|| cancel.is_cancelled(),
            )? {
                conversation[result_message_index]
                    .content
                    .extend(batch.blocks());
                // `batch.loaded` (InstructionsLoaded audit events) is intentionally
                // NOT emitted yet: the fixture asserts only on injected bytes, and
                // routing these through instructions_tracker is a separate verified
                // increment (see .loop/handoff-lazy-wiring.md). Not silently dropped —
                // recorded as owed.
            }
            // Within-turn edit feedback: drain changed-files + LSP
            // diagnostics into THIS tool-result message so the model learns
            // what its edits broke before its next call, instead of only
            // finding out at the next user turn (or finishing the turn on
            // broken code). The producers drain (snapshot refresh / registry
            // delivery-delete), so the user-turn pass cannot re-report them.
            if let Some(home) = crate::config::home_dir() {
                let deny_read = |path: &str| {
                    let subject = windows_unverbatim(path);
                    permissions.denied_rule_matches(
                        "Read",
                        Some(&serde_json::json!({ "file_path": subject.as_ref() })),
                        None,
                    )
                };
                let env = attachments::prompt_attachment_env_for_process(
                    registry.local.workspace().root(),
                    &home,
                    true,
                );
                let diagnostics_sink = registry.lsp_diagnostics.clone();
                let feedback = attachments::drain_edit_feedback_attachments(
                    &mut registry.read_file_state,
                    diagnostics_sink.as_ref(),
                    &env,
                    Some(&deny_read as &dyn Fn(&str) -> bool),
                );
                for attachment in &feedback {
                    conversation[result_message_index]
                        .content
                        .extend(attachments::attachment_content_blocks(attachment, &env));
                }
            }
            // Shell-task completion notifications: drain newly-terminal
            // background shell tasks into the queue so the tool
            // descriptions' "you will be notified when it completes — do
            // not poll" promise is backed by a real producer (agent tasks
            // already notify through the subagent runner's sink). The
            // between-rounds drain below folds them into this same turn.
            if let Ok(background) = registry.local.background_tasks() {
                for notification in background.drain_shell_notifications() {
                    queue.enqueue_task_notification(
                        &tools::shell_task_notification_message(&notification),
                        None,
                    );
                }
            }
            // Between-rounds drain (`src/query.ts:1570-1645`): commands that
            // arrived while the model was answering or while the tools ran are
            // folded into this same user turn as `queued_command` attachments,
            // then removed from the queue. The threshold is `next`, raised to
            // `later` only when this batch ran `Sleep` — exactly
            // `getCommandsByMaxPriority(sleepRan ? 'later' : 'next')` (`:1570`).
            // A slash command or bash-mode entry is not consumed here; both stay
            // queued for the host (`:1576-1582`).
            let max_priority = if turn.tool_calls.iter().any(|call| call.name == "Sleep") {
                QueuePriority::Later
            } else {
                QueuePriority::Next
            };
            let drained = queue.take_between_rounds(max_priority);
            queue.flush_audit();
            if !drained.is_empty() {
                for command in &drained {
                    // Legacy renders a mid-turn human prompt in the transcript;
                    // system-generated ones stay hidden (`messages.ts:3756-3766`).
                    if command.mode == PromptInputMode::Prompt && command.is_meta != Some(true) {
                        tty::record_transcript(tty::TranscriptEntry::user(
                            command.value.extract_text(),
                        ));
                    }
                }
                conversation[result_message_index]
                    .content
                    .extend(attachments::queued_command_blocks(&drained));
            }
            // `src/query.ts:1407-1481` — after a dispatched tool batch, fire this
            // round's optional label generation. Fire-and-forget on its worker
            // thread: legacy assigns the promise and keeps going without
            // awaiting it before the next API call (`:1468`); the result is
            // drained at the top of the next round. Main-thread only: legacy
            // skips subagents (`:1415`, `agent_id` set) because their tool
            // batches never surface in the mobile UI, and this function is the
            // main loop. The result blocks are captured BEFORE `results` moves
            // into the conversation user message below.
            let gate = tool_use_summary::CallerGate {
                emit_tool_use_summaries: config::env_truthy(
                    tool_use_summary::EMIT_TOOL_USE_SUMMARIES_ENV,
                ),
                tool_use_block_count: turn.tool_calls.len(),
                aborted: cancel.is_cancelled(),
                agent_id: None,
            };
            let summary_target = if gate.should_generate() {
                tool_use_summary::SummaryTarget::resolve(
                    &registry.summary_state.model_settings,
                    client,
                )
            } else {
                None
            };
            // ToolSearch reference blocks are not results; pair only real tool_results by ID.
            let result_blocks: Vec<serde_json::Value> = if summary_target.is_some() {
                conversation[result_message_index]
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        api::ContentBlock::ToolResult(result) => Some(result.anthropic_block()),
                        _ => None,
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // Legacy `SkillTool` returns `newMessages`: the expanded skill body is
            // injected as a user turn right after the tool result, so the model
            // actually sees the skill's instructions.
            for prompt in skill_prompts {
                // SkillTool's expanded body is a CLI-injected message. Keep the
                // provider-facing role as `user`, while marking this rich-only
                // transcript row so native Responses replay can skip it without
                // weakening the strict flat/rich alignment gate.
                conversation.push(RichMessage::meta_user(prompt));
            }
            // The `Read` arms' `newMessages`: the `[Image: original …]`
            // coordinate note, PDF page images and a whole-document PDF block
            // each arrive as their own `isMeta` user turn, AFTER the tool
            // results (`FileReadTool.ts:879-890`, `:916-945`, `:999-1016` ->
            // `toolExecution.ts:1566-1570`). Meta because they are CLI-injected,
            // not typed, and legacy's transcript scanner skips those lines when
            // it looks for real turns.
            for blocks in meta_notes {
                conversation.push(RichMessage::meta_blocks(blocks));
            }
            if let Some(target) = summary_target {
                let blocks: Vec<(&str, &str, &serde_json::Value)> = turn
                    .tool_calls
                    .iter()
                    .map(|call| (call.id.as_str(), call.name.as_str(), &call.input))
                    .collect();
                let results_refs: Vec<(&str, &serde_json::Value)> = result_blocks
                    .iter()
                    .map(|block| (block["tool_use_id"].as_str().unwrap_or_default(), block))
                    .collect();
                let infos = tool_use_summary::collect_tool_infos(&blocks, &results_refs);
                if !tool_use_summary::service_skips_empty_batch(&infos) {
                    // Legacy `assistantMessages.at(-1)`'s LAST text block
                    // (`:1420-1428`); `None` renders no context prefix line.
                    let assistant_blocks: Vec<serde_json::Value> = turn
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            api::ContentBlock::Text(text) => {
                                Some(serde_json::json!({"type": "text", "text": text}))
                            }
                            _ => None,
                        })
                        .collect();
                    let last_assistant_text = tool_use_summary::extract_last_assistant_text(
                        if assistant_blocks.is_empty() {
                            None
                        } else {
                            Some(assistant_blocks.as_slice())
                        },
                    );
                    let request = tool_use_summary::build_request(
                        &infos,
                        last_assistant_text,
                        // `isNonInteractiveSession` (`:1472`): the legacy read is
                        // bootstrap state, true whenever the run has no REPL.
                        !tty::interactive_terminal_available(),
                    );
                    let ids: Vec<String> =
                        turn.tool_calls.iter().map(|call| call.id.clone()).collect();
                    registry.summary_state.set(
                        tool_use_summary::spawn_generation(
                            target,
                            request,
                            tool_use_summary::GENERATION_TIMEOUT,
                        ),
                        ids,
                    );
                }
            }
        }
    })();
    // A grant earned through the `Skill` tool lasts for this turn only. Legacy
    // clears `alwaysAllowRules.command` on the next user turn (`REPL.tsx:2733`
    // -- "This also covers the reset: the next non-skill turn passes [] and
    // clears it"). The slash path already restores its grants on exit in
    // `handle_action`; without this the tool path would leak them into later
    // turns of a streamed or interactive session.
    registry.skill_grants = None;
    if outcome.is_err() && !registry.stream {
        // Remove any transient text before the error writer takes stdout.
        // Outside an armed TUI this is a no-op.
        tty::report_turn_event(tty::TurnEvent::TurnFinished);
    }
    // A failed follow-up cannot undo a completed tool's side effects. Recover
    // the paired history through the last result, excluding later failed
    // attempts, just as when loading a session interrupted after tool use.
    let outcome = outcome.map_err(|error| {
        if let Some(id) = last_completed_tool.as_deref()
            && messages
                .last()
                .is_some_and(|message| message.role == "user")
            && let Some(index) = conversation[prior_history_len..]
                .iter()
                .rposition(|message| {
                    message.content.iter().any(|block| match block {
                        api::ContentBlock::ToolResult(result) => result.id == id,
                        api::ContentBlock::ToolReferences { id: call_id, .. } => call_id == id,
                        _ => false,
                    })
                })
        {
            let recovered = session::deserialize_messages_for_resume(
                messages,
                &conversation[..=prior_history_len + index],
            );
            if let Err(save_error) = state.update_with_provider(
                &recovered.messages,
                &recovered.rich_history,
                Some(client.api_format()),
                registry.last_usage.clone(),
                registry.prompt_usage,
            ) {
                return error.context(format!(
                    "could not save completed tool results: {save_error:#}"
                ));
            }
            *messages = recovered.messages;
            *rollback_len = messages.len();
            registry.history = recovered.rich_history;
        }
        error
    });
    match outcome {
        Ok(()) => Ok(()),
        Err(error)
            if api_error_owner.is_some()
                && api::legacy_api_error_text_from_error(&error).is_some() =>
        {
            Err(error)
        }
        // The interactive submitter owns presentation. Propagate the typed error
        // so the caller rolls back the failed turn before returning to the prompt.
        Err(error) if tty::stream_band_live() => Err(error),
        Err(error) => Err(tx.finish_failure(render_provider_failure(error))),
    }
}

struct SessionState {
    locator: Option<SessionLocator>,
    session: Option<Session>,
}

/// The interrupted prompt a resumed transcript handed back, waiting to be
/// re-offered as a session's first turn.
///
/// Legacy's print entry enqueues it in-process (`src/cli/print.ts:1187-1191`),
/// so the query loop's first turn is the prompt the killed turn never answered.
/// This port cannot enqueue it at that point — [`SessionState::open`] runs
/// before the process's `TurnQueue` exists — so the text parks here and the
/// print loop takes it just before its first request. Process-wide for the same
/// reason [`commands::plugin_hooks`] is: the producer is the session load and
/// the consumer is the run loop, with no handle between them. Nothing is stored
/// unless `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` is on, so a process that never
/// resumes an interrupted turn leaves this `None` (which is also why the
/// default-off test corpus cannot observe it).
static PENDING_RESUME_PROMPT: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Park [`PENDING_RESUME_PROMPT`]. See its docs.
fn stash_pending_resume_prompt(prompt: String) {
    *PENDING_RESUME_PROMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prompt);
}

/// Take [`PENDING_RESUME_PROMPT`], leaving it empty: the prompt is re-offered
/// exactly once, like the single `enqueue` legacy performs.
fn take_pending_resume_prompt() -> Option<String> {
    PENDING_RESUME_PROMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

/// Print what a legacy import could not represent.
///
/// `session_jsonl::import` quarantines malformed lines and records every
/// dropped entry in `metadata.migration_warnings` instead of failing the read,
/// so an import can hand back a shorter conversation than the one the user
/// asked to resume. Legacy has no native-session concept and therefore no
/// equivalent message: this is a Rust-side data-safety disclosure, not a
/// migrated behaviour.
///
/// Both `--migrate-session` and the legacy fallback of `--resume`/`--continue`
/// route through here so the CLI has one format for this message.
///
/// Callers must pass a session this process *just imported*. A native session
/// loaded from disk carries the same warnings in its metadata (that field has
/// no `skip_serializing_if`), so reporting on a load would repeat one
/// long-dead import on every later resume.
fn report_migration_warnings(session: &Session) {
    for warning in &session.metadata.migration_warnings {
        eprintln!("codeness: migration warning: {warning}");
    }
}

/// Import a legacy transcript and report what it lost. See
/// [`report_migration_warnings`].
fn import_legacy_reported(
    locator: &SessionLocator,
    source: &std::path::Path,
    requested_id: Option<&str>,
) -> Result<Session> {
    let session = locator.import_legacy(source, requested_id)?;
    report_migration_warnings(&session);
    Ok(session)
}

/// Resolve a `--resume` argument that names neither a Rust-native session nor a
/// unique Rust-native prefix: fall back to the legacy-format `~/.codeness` transcript store
/// and import it. The legacy source is only ever read.
///
/// The lookup goes through the same walker the `/resume` picker lists from
/// ([`list_sessions::list_sessions_impl`]), so a row the picker showed — including
/// one discovered under a git worktree of the current directory — resolves by id.
/// A bare path to a transcript still imports directly.
fn resume_from_legacy(
    locator: &SessionLocator,
    cwd: &std::path::Path,
    id: &str,
) -> Result<Session> {
    let options = list_sessions::ListSessionsOptions {
        dir: Some(cwd.to_path_buf()),
        ..list_sessions::ListSessionsOptions::default()
    };
    if let Ok(candidates) = list_sessions::list_sessions_impl(&options) {
        if let Some(info) = candidates.into_iter().find(|info| info.session_id == id) {
            return import_legacy_reported(locator, &info.file_path, Some(id));
        }
    }
    // The walker lists only UUID-named transcripts because that is what the
    // `/resume` picker may show. An explicit `--resume <id>` is not a picker
    // row: look for the id's own transcript in the project directory the
    // walker would use, so a hand-named or fixture transcript still imports.
    if !id.contains(['/', '\\']) && id != ".." && id != "." {
        if let Ok(home) = crate::session::legacy_config_home() {
            if let Some(project_dir) = list_sessions::find_project_dir(&home, cwd) {
                let candidate = project_dir.join(format!("{id}.jsonl"));
                if candidate.is_file() {
                    return import_legacy_reported(locator, &candidate, Some(id));
                }
            }
        }
    }
    let path = std::path::Path::new(id);
    if path.is_file() && path.extension().is_some_and(|value| value == "jsonl") {
        return import_legacy_reported(locator, path, None);
    }
    // Nothing matched by id, prefix, or legacy transcript. Point at the
    // closest session titles/ids so a typo does not leave the user to
    // rediscover the id from scratch.
    let suggestions = locator
        .list()
        .map(|summaries| crate::session::suggest_sessions(&summaries, id, 3))
        .unwrap_or_default();
    if suggestions.is_empty() {
        bail!(
            "--resume found no matching Rust-native or legacy session: {id}\nRun `codeness session list` to see available sessions."
        )
    }
    bail!(
        "--resume found no matching Rust-native or legacy session: {id}\nDid you mean one of these?\n  {}\nRun `codeness session list` to see all sessions.",
        suggestions.join("\n  ")
    )
}

fn apply_effort_selection(
    selection: &tty::effort_picker::EffortSelection,
    options: &mut Options,
    models: &mut model_runtime::ModelRuntime,
    session_state: &mut SessionState,
) -> Result<(&'static str, bool)> {
    let level =
        cli_args::cli_effort_level(&selection.level).context("invalid effort level")?;
    let preference = (level != "auto").then_some(level);
    let previous_effort = session_state
        .session
        .as_ref()
        .and_then(|session| session.metadata.effort_level.clone());
    if session_state.session.is_some() {
        session_state
            .session
            .as_mut()
            .unwrap()
            .metadata
            .effort_level = Some(level.to_owned());
        #[cfg(test)]
        let save_result = effort_selection_tests::save_session_with_faults(session_state);
        #[cfg(not(test))]
        let save_result = session_state.save();
        if let Err(error) = save_result {
            session_state
                .session
                .as_mut()
                .unwrap()
                .metadata
                .effort_level = previous_effort;
            return Err(error).context("could not save selected effort level to session");
        }
    }
    let saved = if selection.persist && level != "max" {
        #[cfg(test)]
        let settings_result = effort_selection_tests::set_effort_level_with_faults(
            models,
            options,
            preference,
        );
        #[cfg(not(test))]
        let settings_result = models.set_effort_level(options, preference);
        match settings_result {
            Ok(saved) => saved,
            Err(error) => {
                if session_state.session.is_some() {
                    session_state
                        .session
                        .as_mut()
                        .unwrap()
                        .metadata
                        .effort_level = previous_effort;
                    #[cfg(test)]
                    let rollback_result =
                        effort_selection_tests::save_session_with_faults(session_state);
                    #[cfg(not(test))]
                    let rollback_result = session_state.save();
                    if let Err(rollback_error) = rollback_result {
                        return Err(error).context(format!(
                            "could not restore session effort after the settings write failed: {rollback_error:#}"
                        ));
                    }
                }
                return Err(error);
            }
        }
    } else {
        models.apply_session_effort(options, preference);
        false
    };
    Ok((level, saved))
}

impl SessionState {
    fn runtime_id(&self) -> String {
        self.session
            .as_ref()
            .map(|session| session.id.clone())
            .unwrap_or_else(api::process_session_id)
    }

    fn open(
        options: &Options,
        settings: &Settings,
        fresh_worktree: Option<session::PersistedWorktreeSession>,
        persist_session: bool,
    ) -> Result<Self> {
        if !persist_session {
            return Ok(Self {
                locator: None,
                session: None,
            });
        }
        let locator = SessionLocator::new(&settings.data_dir)?;
        // `src/main.tsx:1291-1305`: a CLI `--session-id` must be a UUID and
        // must not already exist (the SDK URL path is exempt—server-assigned
        // tagged ids are not UUIDs).
        if let Some(id) = &options.session_id {
            if options.sdk_url.is_none() {
                if !crate::session::is_uuid(id) {
                    return Err(validation::ValidationError::red(
                        "Invalid session ID. Must be a valid UUID.".to_owned(),
                    )
                    .into());
                }
                if locator.exists(id) {
                    return Err(validation::ValidationError::red(format!(
                        "Session ID {id} is already in use."
                    ))
                    .into());
                }
            }
        }
        let cwd = std::env::current_dir()?;
        let session = if let Some(id) = &options.resume {
            let source = if id.is_empty() {
                match locator.latest_for_cwd(&cwd)? {
                    Some(session) => session,
                    // `-r` with no id means "the newest session here"; a
                    // never-migrated legacy transcript still counts.
                    None => {
                        let imported = locator.resume_legacy(&cwd, None).with_context(|| {
                            format!(
                                "--resume found no session in this working directory ({})",
                                cwd.display()
                            )
                        })?;
                        // Reached only on a fresh import: a native session for
                        // this cwd would have taken the `Some` arm above.
                        report_migration_warnings(&imported);
                        imported
                    }
                }
            } else {
                match locator.load(id) {
                    Ok(session) => session,
                    // An exact-ID file that exists but cannot be read (corrupt
                    // JSON, an unsupported version, or a body whose id differs
                    // from its name) is NOT "no such session". Treating every
                    // load error as a miss sent this branch into `search`,
                    // which could silently resume a *different* session whose
                    // title merely matched the id, and hid the real corruption
                    // behind "found no matching session". Report the read error
                    // and leave the file untouched for manual repair.
                    Err(error) if locator.exists(id) => {
                        return Err(error).with_context(|| {
                            format!(
                                "--resume could not read session {id}; the file was left in \
                                 place for manual repair"
                            )
                        });
                    }
                    Err(_) => {
                        let matches = locator.search(id)?;
                        match matches.as_slice() {
                            [session] => session.clone(),
                            [] => resume_from_legacy(&locator, &cwd, id)?,
                            many => {
                                let ids = many
                                    .iter()
                                    .map(|session| session.id.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                bail!(
                                    "--resume matched multiple Rust-native sessions: {ids}; use an exact session ID"
                                );
                            }
                        }
                    }
                }
            };
            if options.fork_session {
                Some(locator.fork(&source, options.session_id.as_deref())?)
            } else {
                Some(source)
            }
        } else if options.continue_session {
            let source = match locator.latest_for_cwd(&cwd)? {
                Some(session) => session,
                // Legacy fallback: import the newest ~/.codeness transcript for this
                // directory. Read-only against the legacy store; the target Rust
                // session is never overwritten.
                None => {
                    let imported = locator.resume_legacy(&cwd, None).with_context(|| {
                        format!(
                            "--continue found no session in this working directory ({})",
                            cwd.display()
                        )
                    })?;
                    // Reported on the import source, before a `--fork-session`
                    // below: `Session::fork` clears the inherited warnings, so
                    // waiting to report on the fork would lose them.
                    report_migration_warnings(&imported);
                    imported
                }
            };
            if options.fork_session {
                Some(locator.fork(&source, options.session_id.as_deref())?)
            } else {
                Some(source)
            }
        } else if let Some(id) = &options.session_id {
            Some(locator.new_or_load(id)?)
        } else {
            Some(locator.create(None)?)
        };
        let mut session = session;
        if let (Some(current), Some(message_count)) = (&mut session, options.rewind_to) {
            if let Ok(mut history) =
                file_history::FileHistory::open(&settings.state_dir, &current.id, cwd.clone())
            {
                restore_legacy_file_history(&mut history, current);
                let _ = history.rewind(&format!("message-count-{message_count}"));
            }
            current.rewind_to(message_count)?;
            locator.save(current)?;
        }
        // `loadConversationForResume` deserializes every resumed transcript
        // (`src/utils/conversationRecovery.ts:456-592`); a native session is
        // loaded as persisted, so the same filters and interruption markers
        // must be applied here. Kept in memory: the legacy pass is a load-time
        // transform, not a rewrite of the transcript.
        //
        // The interruption verdict is CONSUMED here rather than discarded:
        // legacy's auto-resume consumer (`src/cli/print.ts:1169-1192`) removes
        // the interrupted prompt and the sentinel that closes it so the model
        // sees the prompt exactly once, and the print loop re-offers the text
        // as the FIRST turn (see [`take_pending_resume_prompt`]). The gate is
        // `CLAUDE_CODE_RESUME_INTERRUPTED_TURN`; when it is off the prompt stays
        // in the transcript exactly as before.
        if let Some(current) = &mut session {
            let interruption = current.prepare_for_resume();
            // Legacy `restoreSkillStateFromMessages`
            // (`src/utils/conversationRecovery.ts:382-403`): suppress the next
            // skill-listing attachment when the resumed transcript already has
            // one, so resume does not re-announce the same ~600 tokens.
            if session::restore_skill_state_from_entries(&current.transcript).suppress_skill_listing
            {
                attachments::suppress_process_skill_listing();
            }
            if cli_args::resume_interrupted_turn_enabled()
                && let Some(prompt) = current.take_interrupted_prompt(interruption)
            {
                stash_pending_resume_prompt(prompt.content);
            }
        }
        // `processResumedConversation`'s file half (`sessionRestore.ts:435-488`).
        // `--fork-session` skips both pointer calls because the fork's file is
        // materialized lazily, exactly like legacy's `opts.forkSession` arm.
        let resumed = options.resume.is_some() || options.continue_session;
        let file_plan = session::ResumedFilePlan::for_resume(options.fork_session);
        if resumed
            && !options.fork_session
            && let (Some(current), Ok(home), Ok(cwd)) = (
                session.as_ref(),
                session::legacy_config_home(),
                std::env::current_dir(),
            )
        {
            // `recordingState` was installed under the startup process id;
            // rename its file before the resumed id is published. The helper is
            // inert unless the legacy recorder gate is on (`USER_TYPE=ant` +
            // `CLAUDE_CODE_TERMINAL_RECORDING=1`), like legacy's null pointer.
            let previous_session_id = api::process_session_id();
            if file_plan.rename_recording
                && let Err(error) = session::rename_recording_for_session(
                    &home,
                    &cwd,
                    &previous_session_id,
                    &current.id,
                )
            {
                eprintln!("codeness: could not rename terminal recording: {error}");
            }
        }
        // `processResumedConversation`'s worktree half (`sessionRestore.ts:332-366`,
        // `:467-472`): a fresh `--worktree` record outranks the transcript and is
        // re-asserted here, where the transcript restore is decided; otherwise a
        // resumed session that last exited inside a worktree re-enters it, or
        // records that the directory is gone. `--fork-session` skips the
        // transcript restore, never the fresh record: setup already ran
        // `saveWorktreeState` for it (`src/setup.ts:278`).
        let wants_worktree = (resumed && !options.fork_session) || fresh_worktree.is_some();
        if wants_worktree
            && let (Some(current), Ok(cwd)) = (session.as_mut(), std::env::current_dir())
        {
            // The record's `sessionId` is the id the locator minted above;
            // startup builds the value before that id exists.
            let fresh = fresh_worktree.map(|mut record| {
                record.session_id = current.id.clone();
                record
            });
            let _ = current
                .restore_worktree_for_resume(fresh, &cwd, |path| std::env::set_current_dir(path));
        }
        if let Some(current) = &session {
            api::set_process_session_id(&current.id);
        }
        let mut state = Self {
            locator: Some(locator),
            session,
        };
        state.apply_resumed_file_plan(options.fork_session, resumed)?;
        Ok(state)
    }

    /// The `resetSessionFilePointer` / `adoptResumedSessionFile` pair from
    /// `processResumedConversation` (`src/utils/sessionRestore.ts:442-488`).
    ///
    /// The non-fork resume arm resets the pointer before metadata restore and
    /// adopts the resumed transcript after it; a fork leaves the pointer unset
    /// because `useLogMessages` materializes a fresh file lazily; every other
    /// shape (fresh create, `--session-id`) owns its target path from the start.
    fn apply_resumed_file_plan(&mut self, fork_session: bool, resumed: bool) -> Result<()> {
        let Some(locator) = &self.locator else {
            return Ok(());
        };
        let Some(current) = self.session.as_mut() else {
            return Ok(());
        };
        if fork_session {
            current.session_file = None;
            return Ok(());
        }
        let path = locator.store().resolve_path(&current.id)?;
        if resumed {
            let plan = session::ResumedFilePlan::for_resume(false);
            if plan.reset_pointer {
                current.session_file = None;
            }
            if plan.adopt_resumed_file {
                current.session_file = Some(path);
            }
        } else {
            current.session_file = Some(path);
        }
        Ok(())
    }

    fn update_with_provider(
        &mut self,
        messages: &[Message],
        rich_history: &[RichMessage],
        provider: Option<ApiFormat>,
        last_usage: Option<serde_json::Value>,
        prompt_usage: tokens::PromptOutputUsage,
    ) -> Result<()> {
        // L7plan: drain ExitPlanMode's queued plan snapshots (fired from
        // `tools::plan_mode::exit` after the edited-plan write,
        // `ExitPlanModeV2Tool.ts:256-261`). The remote gate ran at queue time;
        // this is the write half (`persistFileSnapshotIfRemote` ->
        // `recordTranscript`). Drained even when persistence is off, mirroring
        // legacy's `shouldSkipPersistence` no-op.
        let pending_plan_snapshots = plans::take_pending_file_snapshots();
        if let (Some(locator), Some(session)) = (&self.locator, &mut self.session) {
            let mut updated = session.clone();
            updated.messages = messages.to_vec();
            updated.rich_history = rich_history.to_vec();
            // Legacy `saveCurrentSessionCosts` (`cost-tracker.ts:143-160`) runs
            // with the turn commit; the per-model snapshot and the newest usage
            // are what `restoreCostStateForSession` and
            // `tokenCountFromLastAPIResponse` read on the next resume.
            updated.record_last_usage(last_usage);
            updated.metadata.last_prompt_output_usage = prompt_usage.multiple();
            updated.record_cost_state();
            if let Some(provider) = provider {
                updated.record_rich_provider(provider);
            }
            for plan_path in pending_plan_snapshots {
                persist_file_snapshot_if_remote(&mut updated, Some(&plan_path), true);
            }
            updated.touch();
            locator.save(&updated)?;
            *session = updated;
        }
        Ok(())
    }

    /// Append this pass's `content-replacement` decisions to the session
    /// transcript and persist them, so a later `--resume` reconstructs the
    /// replacement map instead of freezing every prior result.
    ///
    /// Legacy issues `recordContentReplacement` from the query loop as a
    /// fire-and-forget promise (`src/query.ts:379-388`) and logs a failure
    /// without failing the turn; this helper keeps that contract. The write is
    /// a no-op when persistence is off (`locator`/`session` absent), which is
    /// legacy's `shouldSkipPersistence` arm.
    fn record_content_replacements(
        &mut self,
        records: &[tools::tool_result_budget::ToolResultReplacementRecord],
    ) {
        let written = match self.session.as_mut() {
            Some(session) => session.record_content_replacements(records),
            None => 0,
        };
        if written == 0 {
            return;
        }
        if let Err(error) = self.save() {
            eprintln!("codeness: could not record tool-result replacement state: {error}");
        }
    }

    fn save(&self) -> Result<()> {
        if let (Some(locator), Some(session)) = (&self.locator, &self.session) {
            locator.save(session)?;
        }
        Ok(())
    }

    /// Start a new conversation lineage while leaving the previous session
    /// intact for explicit resume/search. This matches the legacy `/clear`
    /// contract more closely than truncating the existing transcript.
    fn clear_conversation(
        &mut self,
        messages: &mut Vec<Message>,
        rich_history: &mut Vec<RichMessage>,
    ) -> Result<()> {
        let parent_id = self.session.as_ref().map(|session| session.id.clone());
        let retained: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "system")
            .cloned()
            .collect();
        let retained_history = session::reconcile_rich_history(&retained, &[]);
        if let Some(locator) = &self.locator {
            let mut fresh = locator.create(None)?;
            fresh.parent_id = parent_id;
            fresh.messages = retained.clone();
            fresh.rich_history = retained_history.clone();
            if let Some(previous) = self.session.as_ref() {
                fresh.metadata.default_system_prompt_append =
                    previous.metadata.default_system_prompt_append.clone();
                fresh.metadata.cwd = previous.metadata.cwd.clone();
                // `clearSessionMetadata` wiped the cache and the clear re-saves
                // the *live* record (`clear/conversation.ts:236-241`), name and
                // transcript value together — the line this replaces copied the
                // name alone, which is how a name outlived its record.
                carry_worktree_state(previous, &mut fresh);
            }
            fresh.touch();
            locator.save(&fresh)?;
            // `/clear` starts a new lineage, and legacy regenerates
            // `STATE.sessionId` for exactly this call
            // (`src/commands/clear/conversation.ts:203`) — so metadata's
            // `session_id` changes with it.
            api::set_process_session_id(&fresh.id);
            self.session = Some(fresh);
        } else {
            // No locator (persistence off): legacy still regenerates a fresh
            // process session id on `/clear`, so mint one rather than keeping
            // the lazily-minted previous one.
            api::set_process_session_id(&api::new_uuid());
            self.session = None;
        }
        *messages = retained;
        *rich_history = retained_history;
        Ok(())
    }
}

















































































#[cfg(test)]
mod effort_selection_tests {
    use super::*;
    use config::{ProviderCatalog, ProviderCatalogBackend, SettingsPaths};
    use std::{cell::RefCell, collections::BTreeMap, path::Path};
    use tty::effort_picker::EffortSelection;

    const ORIGINAL_SETTINGS: &[u8] = br#"{
    "effortLevel": "low",
    "unrelated": "preserve me"
}
"#;
    const SESSION_SAVE_ERROR: &str = "injected session save failure";
    const SETTINGS_WRITE_ERROR: &str = "injected user settings write failure";
    const ROLLBACK_SAVE_ERROR: &str = "injected session rollback save failure";

    #[derive(Default)]
    struct Faults {
        session_save_calls: usize,
        fail_session_save_on: Option<(usize, &'static str)>,
        settings_write_error: Option<&'static str>,
    }

    thread_local! {
        static FAULTS: RefCell<Faults> = RefCell::new(Faults::default());
    }

    struct FaultGuard;

    impl FaultGuard {
        fn new(faults: Faults) -> Self {
            FAULTS.with(|slot| *slot.borrow_mut() = faults);
            Self
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.with(|slot| *slot.borrow_mut() = Faults::default());
        }
    }

    pub(super) fn save_session_with_faults(session_state: &SessionState) -> Result<()> {
        let failure = FAULTS.with(|slot| {
            let mut faults = slot.borrow_mut();
            faults.session_save_calls += 1;
            faults.fail_session_save_on.and_then(|(call, message)| {
                (call == faults.session_save_calls).then_some(message)
            })
        });
        if let Some(message) = failure {
            Err(anyhow::Error::msg(message))
        } else {
            session_state.save()
        }
    }

    pub(super) fn set_effort_level_with_faults(
        models: &mut model_runtime::ModelRuntime,
        options: &mut Options,
        level: Option<&str>,
    ) -> Result<bool> {
        let failure = FAULTS.with(|slot| slot.borrow().settings_write_error);
        if let Some(message) = failure {
            Err(anyhow::Error::msg(message))
        } else {
            models.set_effort_level(options, level)
        }
    }

    fn session_save_calls() -> usize {
        FAULTS.with(|slot| slot.borrow().session_save_calls)
    }

    fn options() -> Options {
        let mut options = <Options as clap::Parser>::try_parse_from(["codeness"]).unwrap();
        options.bare = true;
        options
    }

    fn settings(root: &Path) -> Settings {
        Settings {
            api_format: ApiFormat::Anthropic,
            provider: Some(provider_types::ProviderKind::Anthropic),
            base_url: "https://example.invalid".into(),
            model: "test-model".into(),
            max_tokens: None,
            api_key: String::new(),
            bearer_auth: false,
            headers: BTreeMap::new(),
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            data_dir: root.join("data"),
        }
    }

    fn catalog() -> ProviderCatalog {
        ProviderCatalog {
            backend: ProviderCatalogBackend::Native,
            current_provider_id: None,
            providers: Vec::new(),
        }
    }

    struct Fixture {
        _env: env_guard::EnvGuard,
        _temp: tempfile::TempDir,
        paths: SettingsPaths,
        settings: Settings,
        catalog: ProviderCatalog,
        options: Options,
        models: model_runtime::ModelRuntime,
        session_state: SessionState,
        session_id: Option<String>,
    }

    impl Fixture {
        fn new(with_session: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let env = env_guard::EnvGuard::set_multiple(&[
                (
                    "CODENESS_CONFIG_DIR",
                    root.join("env-codeness-home").to_str().unwrap(),
                ),
                (
                    "CLAUDE_CONFIG_DIR",
                    root.join("env-legacy-home").to_str().unwrap(),
                ),
                ("CODENESS_MIRROR_LEGACY_SESSION", "1"),
                ("CLAUDE_CODE_EFFORT_LEVEL", ""),
            ]);
            let paths = SettingsPaths::from_parts(
                root.join("codeness-home"),
                root.join("legacy-home"),
                root.join("cwd"),
                root.join("managed"),
            );
            let user_settings = paths.user_settings_file();
            std::fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
            std::fs::write(user_settings, ORIGINAL_SETTINGS).unwrap();
            let settings = settings(root);
            let catalog = catalog();
            let mut options = options();
            options.effort = Some("low".into());
            let models = model_runtime::ModelRuntime::with_catalog(
                &options,
                &settings,
                paths.clone(),
                catalog.clone(),
            )
            .unwrap();
            let session_root = root.join("sessions");
            let (locator, session, session_id) = if with_session {
                let locator = SessionLocator::new(&session_root).unwrap();
                let mut session = Session::new(None);
                session.metadata.effort_level = Some("low".into());
                let session_id = session.id.clone();
                locator.save(&session).unwrap();
                (Some(locator), Some(session), Some(session_id))
            } else {
                (None, None, None)
            };
            Self {
                _env: env,
                _temp: temp,
                paths,
                settings,
                catalog,
                options,
                models,
                session_state: SessionState { locator, session },
                session_id,
            }
        }

        fn apply(&mut self, level: &str, persist: bool) -> Result<(&'static str, bool)> {
            apply_effort_selection(
                &EffortSelection {
                    level: level.into(),
                    persist,
                },
                &mut self.options,
                &mut self.models,
                &mut self.session_state,
            )
        }

        fn assert_runtime(&self, expected: &str) {
            assert_eq!(self.options.effort.as_deref(), Some(expected));
            assert_eq!(self.models.app_effort_level().as_deref(), Some(expected));
            assert_eq!(self.models.request_effort().as_deref(), Some(expected));
        }

        fn assert_in_memory_session(&self, expected: &str) {
            assert_eq!(
                self.session_state
                    .session
                    .as_ref()
                    .unwrap()
                    .metadata
                    .effort_level
                    .as_deref(),
                Some(expected)
            );
        }

        fn reload_session(&self) -> Session {
            self.session_state
                .locator
                .as_ref()
                .unwrap()
                .load(self.session_id.as_deref().unwrap())
                .unwrap()
        }

        fn assert_saved_session(&self, expected: &str) {
            assert_eq!(
                self.reload_session().metadata.effort_level.as_deref(),
                Some(expected)
            );
        }

        fn settings_bytes(&self) -> Vec<u8> {
            std::fs::read(self.paths.user_settings_file()).unwrap()
        }

        fn assert_settings_unchanged(&self) {
            assert_eq!(self.settings_bytes(), ORIGINAL_SETTINGS);
        }
    }

    fn assert_saved_and_restored(selection: EffortSelection, expected: &'static str) {
        let mut fixture = Fixture::new(true);
        fixture.assert_runtime("low");
        fixture.assert_settings_unchanged();

        let (level, saved) = fixture.apply(&selection.level, selection.persist).unwrap();
        assert_eq!(level, expected);
        assert!(!saved);
        fixture.assert_runtime(expected);
        fixture.assert_in_memory_session(expected);
        fixture.assert_saved_session(expected);
        fixture.assert_settings_unchanged();

        let reloaded = fixture.reload_session();
        let mut resumed_options = options();
        apply_resumed_runtime_configuration(&mut resumed_options, Some(&reloaded));
        assert_eq!(resumed_options.effort.as_deref(), Some(expected));
        let resumed_models = model_runtime::ModelRuntime::with_catalog(
            &resumed_options,
            &fixture.settings,
            fixture.paths.clone(),
            fixture.catalog.clone(),
        )
        .unwrap();
        assert_eq!(resumed_models.app_effort_level().as_deref(), Some(expected));
        assert_eq!(resumed_models.request_effort().as_deref(), Some(expected));
    }

    #[test]
    fn session_only_selection_survives_reload_without_a_model_request() {
        assert_saved_and_restored(
            EffortSelection {
                level: "high".into(),
                persist: false,
            },
            "high",
        );
    }

    #[test]
    fn max_selection_survives_reload_without_a_model_request() {
        assert_saved_and_restored(
            EffortSelection {
                level: "max".into(),
                persist: false,
            },
            "max",
        );
    }

    #[test]
    fn max_selection_stays_session_only_even_when_persistence_is_requested() {
        assert_saved_and_restored(
            EffortSelection {
                level: "max".into(),
                persist: true,
            },
            "max",
        );
    }

    #[test]
    fn persistent_selection_with_session_updates_session_runtime_and_settings() {
        let mut fixture = Fixture::new(true);
        fixture.assert_runtime("low");
        fixture.assert_in_memory_session("low");
        fixture.assert_saved_session("low");
        fixture.assert_settings_unchanged();

        let (level, saved) = fixture.apply("high", true).unwrap();

        assert_eq!(level, "high");
        assert!(saved);
        fixture.assert_runtime("high");
        fixture.assert_in_memory_session("high");
        fixture.assert_saved_session("high");
        let settings_bytes = fixture.settings_bytes();
        assert_ne!(settings_bytes, ORIGINAL_SETTINGS);
        let user: serde_json::Value = serde_json::from_slice(&settings_bytes).unwrap();
        assert_eq!(user["effortLevel"], "high");
        assert_eq!(user["unrelated"], "preserve me");
    }

    #[test]
    fn persistent_selection_without_a_session_updates_runtime_and_settings() {
        let mut fixture = Fixture::new(false);

        let (level, saved) = fixture.apply("high", true).unwrap();

        assert_eq!(level, "high");
        assert!(saved);
        fixture.assert_runtime("high");
        let user: serde_json::Value = serde_json::from_slice(&fixture.settings_bytes()).unwrap();
        assert_eq!(user["effortLevel"], "high");
        assert_eq!(user["unrelated"], "preserve me");
    }

    #[test]
    fn failed_session_save_leaves_runtime_settings_and_metadata_unchanged() {
        let mut fixture = Fixture::new(true);
        let _faults = FaultGuard::new(Faults {
            fail_session_save_on: Some((1, SESSION_SAVE_ERROR)),
            ..Faults::default()
        });

        let error = fixture.apply("high", true).unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("could not save selected effort level to session"));
        assert!(message.contains(SESSION_SAVE_ERROR));
        assert_eq!(session_save_calls(), 1);
        fixture.assert_runtime("low");
        fixture.assert_in_memory_session("low");
        fixture.assert_saved_session("low");
        fixture.assert_settings_unchanged();
    }

    #[test]
    fn failed_settings_write_rolls_back_session_and_preserves_runtime() {
        let mut fixture = Fixture::new(true);
        let _faults = FaultGuard::new(Faults {
            settings_write_error: Some(SETTINGS_WRITE_ERROR),
            ..Faults::default()
        });

        let error = fixture.apply("high", true).unwrap_err();

        assert!(format!("{error:#}").contains(SETTINGS_WRITE_ERROR));
        assert_eq!(session_save_calls(), 2);
        fixture.assert_runtime("low");
        fixture.assert_in_memory_session("low");
        fixture.assert_saved_session("low");
        fixture.assert_settings_unchanged();
    }

    #[test]
    fn failed_settings_write_and_rollback_leave_disk_new_but_memory_and_runtime_old() {
        let mut fixture = Fixture::new(true);
        fixture.assert_saved_session("low");
        let _faults = FaultGuard::new(Faults {
            fail_session_save_on: Some((2, ROLLBACK_SAVE_ERROR)),
            settings_write_error: Some(SETTINGS_WRITE_ERROR),
            ..Faults::default()
        });

        let error = fixture.apply("high", true).unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains(SETTINGS_WRITE_ERROR), "{message}");
        assert!(
            message.contains("could not restore session effort after the settings write failed"),
            "{message}"
        );
        assert!(message.contains(ROLLBACK_SAVE_ERROR), "{message}");
        assert_eq!(session_save_calls(), 2);
        fixture.assert_runtime("low");
        fixture.assert_in_memory_session("low");
        fixture.assert_saved_session("high");
        fixture.assert_settings_unchanged();
    }
}

fn migrate_session(options: &Options, source: &std::path::Path) -> Result<()> {
    let data_dir = Settings::session_data_dir(options)?;
    let locator = SessionLocator::new(data_dir)?;
    let session = locator.migrate_jsonl(source, options.session_id.as_deref())?;
    println!(
        "Migrated legacy JSONL session {} into Rust-native session {}",
        source.display(),
        session.id
    );
    report_migration_warnings(&session);
    Ok(())
}





























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































