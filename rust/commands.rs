use anyhow::{Context, Result, bail};
use std::path::Path;

use crate::{
    cli_args::{Command, GenericArgs, Options},
    config::{self, ApiFormat, Settings},
    direct_connect::{
        CreateSessionRequest, DirectConnectConfig, create_direct_connect_session,
        normalize_open_target, normalize_unix_open_target, run_headless,
        validate_websocket_transport,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandType {
    Local,
    LocalJsx,
    Prompt,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub kind: CommandType,
}

/// The built-in slash-command registry.
///
/// Every entry stays registered here — including the commands legacy removes
/// while it builds its own list — because Rust resolves a typed `/name` through
/// [`find_command`], preserving implemented behavior and reporting explicitly
/// unavailable handlers instead of falling through as unknown commands. Legacy
/// gates a different surface:
/// `INTERNAL_ONLY_COMMANDS` is appended only when `USER_TYPE === 'ant'`
/// (`src/commands.ts:351-353`) and the build-time `feature()` flags are resolved
/// at module load, so a false flag spreads the entry away (`:70-84`, `:108`,
/// `:328-349`). Both filters run at list-build time and the slash dispatcher
/// parses against that already-filtered array
/// (`hasCommand`/`getCommand` at `src/commands.ts:696-727`, called from
/// `src/utils/processUserInput/processSlashCommand.tsx:333,526`), so in an
/// external build the gated command is neither advertised nor invocable.
///
/// The port's choice, per the CLI-surface audit: keep these registered and hide
/// them from the advertised surfaces (the listing, `/skills`, and the `/`
/// typeahead), which is what `builtInCommandNames()` proves an external build
/// shows. [`crate::command_registry::is_advertised`] carries the split, and the
/// registration sites for the gated names are annotated below.
pub const BUILTIN_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "help",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "clear",
        aliases: &["reset", "new"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "exit",
        aliases: &["quit"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "model",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "session",
        // src/commands/session/index.ts:7 `aliases: ['remote']`
        aliases: &["remote"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "branch",
        aliases: &["fork"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "resume",
        // src/commands/resume/index.ts:6 `aliases: ['continue']`
        aliases: &["continue"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "doctor",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        // CodeNess-only: the read-only diagnostic pane over `error.log`'s ring.
        // It has no legacy counterpart (`src/commands/` has no `logs/`), so it
        // is advertised here and nowhere legacy's parity lists are asserted.
        name: "logs",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "agents",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "memory",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "hooks",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "cost",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "stats",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "usage",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "init",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    CommandSpec {
        name: "review",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    CommandSpec {
        name: "security-review",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    CommandSpec {
        name: "statusline",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    // Registered but not advertised: legacy keeps this in
    // `INTERNAL_ONLY_COMMANDS` (`src/commands.ts:237`), appended only under
    // `USER_TYPE === 'ant'` (`:351-353`).
    CommandSpec {
        name: "init-verifiers",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    CommandSpec {
        name: "insights",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    // Registered but not advertised: `INTERNAL_ONLY_COMMANDS`
    // (`src/commands.ts:232`), ant-only (`:351-353`).
    CommandSpec {
        name: "commit",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    // Registered but not advertised: `INTERNAL_ONLY_COMMANDS`
    // (`src/commands.ts:233`), ant-only (`:351-353`).
    CommandSpec {
        name: "commit-push-pr",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    CommandSpec {
        name: "config",
        // src/commands/config/index.ts `aliases: ['settings']`
        aliases: &["settings"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "export",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "rename",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "copy",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "provider",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "status",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "release-notes",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "context",
        aliases: &[],
        kind: CommandType::Local,
    },
    // Regular compatibility command advertised by the headless surface. Its
    // implementation is not ported yet; command_registry marks it unavailable
    // rather than routing it through bundled-skill handling.
    CommandSpec {
        name: "context-search",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "diff",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "files",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "output-style",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "compact",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "plan",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "effort",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "permissions",
        aliases: &["allowed-tools"],
        kind: CommandType::Local,
    },
    // CodeNess extension, not a legacy slash command: no `name: 'history'` in
    // `src/commands`, and the probed `builtInCommandNames()` set (95) omits it.
    // The handler queries the session's own message history, so it is a
    // harmless read-only superset; kept registered and advertised.
    CommandSpec {
        name: "history",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "add-model",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "remove-model",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "tag",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "rewind",
        aliases: &["checkpoint"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "login",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "logout",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "mcp",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "plugin",
        aliases: &["plugins", "marketplace"],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "theme",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "vim",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "tasks",
        aliases: &["bashes"],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "add-dir",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "keybindings",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "terminal-setup",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "upgrade",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "feedback",
        aliases: &["bug"],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "ide",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // Wave: commands that were present in legacy and absent from this registry.
    // Kinds follow the legacy `type` field of each command module.
    CommandSpec {
        name: "advisor",
        aliases: &[],
        kind: CommandType::Local,
    },
    // `src/commands/remote-setup/index.ts:5-7` — `type: 'local-jsx'`,
    // registered under the name `web-setup` (NOT `remote-setup`), no aliases.
    CommandSpec {
        name: "web-setup",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "color",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "heapdump",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "fuck",
        aliases: &["nuke", "factory-reset"],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "install-slack-app",
        aliases: &[],
        kind: CommandType::Local,
    },
    // `/chrome` — legacy `src/commands/chrome/index.ts:4-11`: `name: 'chrome'`,
    // `type: 'local-jsx'`, `availability: ['claude-ai']`, no aliases, and no
    // `supportsNonInteractive`, so `src/commands.ts:491-493` plus the headless
    // filter drop it for a non-subscriber or a piped run.
    CommandSpec {
        name: "chrome",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "mobile",
        aliases: &["ios", "android"],
        kind: CommandType::LocalJsx,
    },
    // /stickers is deliberately absent: the operator removed it after a
    // vendor 403. Do not restore the command or its external launcher.
    CommandSpec {
        name: "model-selection",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "reload-plugins",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "pr-comments",
        aliases: &[],
        kind: CommandType::Prompt,
    },
    // Registered but not advertised: legacy requires the module only under
    // `feature('VOICE_MODE')` (`src/commands.ts:84-86`), statically false here.
    CommandSpec {
        name: "voice",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "fast",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "extra-usage",
        aliases: &[],
        kind: CommandType::Local,
    },
    // Registered but not advertised: legacy requires the module only under
    // `USER_TYPE === 'ant'` (`src/commands.ts:52-55`).
    CommandSpec {
        name: "agents-platform",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "privacy-settings",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "remote-env",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // Registered but not advertised: `INTERNAL_ONLY_COMMANDS`
    // (`src/commands.ts:240`), ant-only (`:351-353`).
    CommandSpec {
        name: "bridge-kick",
        aliases: &[],
        kind: CommandType::Local,
    },
    // Registered but not advertised: legacy's command is `bridge` behind
    // `feature('BRIDGE_MODE')` (`src/commands.ts:77-79`) and its own
    // `isEnabled()` re-tests the same flag (`src/commands/bridge/index.ts:5-18`).
    // `rc` is legacy's declared alias, not an invention (`index.ts:15`).
    CommandSpec {
        name: "remote-control",
        aliases: &["rc"],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "ultrareview",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "thinkback-play",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "think-back",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "install-github-app",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // CodeNess extension, not a legacy slash command. Legacy's `install` is the
    // module at `src/commands/install.tsx:279-281`, but that file's own comment
    // reads "This is only used from cli.tsx, not as a slash command" (:278), and
    // it is absent from the probed `builtInCommandNames()` set (95, USER_TYPE
    // unset). Rust surfaces the same native-build install as a slash command;
    // kept registered and advertised.
    CommandSpec {
        name: "install",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "desktop",
        aliases: &["app"],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "passes",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "rate-limit-options",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // Registered but not advertised: legacy requires the module only under
    // `feature('KAIROS') || feature('KAIROS_BRIEF')` (`src/commands.ts:70-73`),
    // statically false here.
    CommandSpec {
        name: "brief",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "sandbox",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // `/btw` — legacy `src/commands/btw/index.ts:3-13` (`type: 'local-jsx'`,
    // `immediate: true`, no `isEnabled`/`availability`).
    CommandSpec {
        name: "btw",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    // `/ultraplan` — legacy `src/commands/ultraplan.tsx:461-470`. Registered so
    // the name resolves, but `isEnabled()` is `"external" === 'ant'` (:466),
    // which is false for this restored external build; the Rust gate
    // `gates.ultraplan_enabled` models that and stays closed unless a local
    // ant-style override is set. `argumentHint: '<prompt>'`.
    CommandSpec {
        name: "ultraplan",
        aliases: &[],
        kind: CommandType::LocalJsx,
    },
    CommandSpec {
        name: "workspace",
        aliases: &["ws"],
        kind: CommandType::Local,
    },
];

pub fn find_command<'a>(name: &str, commands: &'a [CommandSpec]) -> Option<&'a CommandSpec> {
    commands
        .iter()
        .find(|command| command.name == name || command.aliases.contains(&name))
}

pub fn dispatch_command(
    command: &Command,
    shutdown: &crate::lifecycle::ShutdownController,
    options: &Options,
) -> Result<()> {
    let (name, args) = match command {
        Command::Mcp(args) => ("mcp", args),
        Command::Server(args) => ("server", args),
        Command::Ssh(args) => ("ssh", args),
        Command::Open(args) => ("open", args),
        Command::Auth(args) => ("auth", args),
        Command::Provider(args) => ("provider", args),
        Command::Status(args) => ("status", args),
        Command::Context(args) => ("context", args),
        Command::Compact(args) => ("compact", args),
        Command::Permissions(args) => ("permissions", args),
        Command::Effort(args) => ("effort", args),
        Command::AddModel(args) => ("add-model", args),
        Command::RemoveModel(args) => ("remove-model", args),
        Command::Plugin(args) => ("plugin", args),
        Command::Plugins(args) => ("plugins", args),
        Command::SetupToken(args) => ("setup-token", args),
        Command::Agents(args) => ("agents", args),
        Command::AutoMode(args) => ("auto-mode", args),
        Command::RemoteControl(args) => ("remote-control", args),
        Command::Config(args) => ("config", args),
        Command::Session(args) => ("session", args),
        Command::Skills(args) => ("skills", args),
        Command::Worktree(args) => ("worktree", args),
        Command::Doctor(args) => ("doctor", args),
        Command::Update(args) => ("update", args),
        Command::Install(args) => ("install", args),
        Command::Up(args) => ("up", args),
        Command::Log(args) => ("log", args),
        Command::Error(args) => ("error", args),
        Command::Export(args) => ("export", args),
        Command::Task(args) => ("task", args),
        Command::Completion(args) => ("completion", args),
        Command::Remote(args) => ("remote", args),
    };
    // A help request on the five legacy verbs is answered here, before routing,
    // because the handlers they route to own their own option grammar and live
    // in files this lane does not edit: `agents --help` would otherwise fall into
    // `agents::parse_setting_sources`'s `usage: codeness agents ...` bail,
    // `setup-token --help` into `auth::setup_token_command`'s unknown-option bail,
    // `install --help` into `install_command`'s, `doctor --help`/`update --help`
    // into `service_notice`'s refusals. Legacy prints commander's help block for
    // all five at rc 0 (measured — see `subcommand_help_text`), and doing it here
    // keeps the byte-for-byte text next to the dispatch it belongs to rather than
    // scattering a branch across five handlers.
    if let Some(text) = subcommand_help_text(name, args) {
        print!("{text}");
        return Ok(());
    }
    match name {
        "mcp" => mcp_command(args, shutdown),
        "plugin" | "plugins" => plugin_command(args),
        "auth" => crate::auth::command(args),
        "provider" => provider_command(args),
        "status" => status_command(args),
        "context" => context_command(args, options),
        "compact" => bail!("compact must run through the active Rust session"),
        "skills" => skills_command(args),
        "permissions" => permissions_command(args, shutdown),
        "history" => history_command(args),
        "effort" => effort_command(args),
        "add-model" => provider_model_command(args, true),
        "remove-model" => provider_model_command(args, false),
        "config" => config_command(args),
        "session" => session_command(args),
        "worktree" => worktree_command(args),
        "workspace" => workspace_command(args),
        "server" => server_command(args),
        "completion" => completion_command(args),
        _ => service_notice(name, args),
    }
}

fn mcp_command(args: &GenericArgs, shutdown: &crate::lifecycle::ShutdownController) -> Result<()> {
    // The Rust path-based form is checked BEFORE the legacy grammar: a legacy
    // verb name followed by a `.json` positional is this CLI's own contract, and
    // no legacy server name can ever look like one, because `addMcpConfig`
    // rejects a name containing a dot (`config.ts:630`). Doing it here rather
    // than inside the parser is what lets `mcp list x.json` keep working while
    // `mcp list extra` still reports legacy's `too many arguments`.
    if let (Some(verb), Some(path)) = (args.args.first(), args.args.get(1)) {
        let rest = &args.args[1..];
        // The arity test is part of the gate, not an afterthought. Without it
        // `mcp remove x.json` — a perfectly legal legacy call, since `remove`
        // never validates the name pattern, it only looks the name up — would be
        // swallowed by the Rust form and answer with the usage blob instead of
        // legacy's `No MCP server found with name: "x.json"`. Requiring the exact
        // number of trailing arguments each Rust form consumes leaves every other
        // shape to the legacy grammar.
        let rust_arity = match verb.as_str() {
            "list" => rest.len() == 1,
            "get" | "remove" => rest.len() == 2,
            "add" => rest.len() >= 2,
            _ => false,
        };
        if rust_arity && path.to_ascii_lowercase().ends_with(".json") {
            // `mcp list`/`prompts`/`resources` drive the same registry the
            // session does, so they must honour `--mcp-tool-prefix` too — a user
            // inspecting names with `mcp list` should see exactly what the model
            // would. Reads the flag from the live command line because this
            // subcommand path is dispatched before `Options` is otherwise used.
            let prefix = effective_policy_options()
                .map(|options| options.mcp_tool_prefix)
                .unwrap_or_default();
            return mcp_rust_only_command(verb, rest, shutdown, prefix);
        }
    }
    // Legacy's program name is `codeness-legacy` (`src/main.tsx:974`); this CLI's
    // is `codeness`, and the help text carries it, so the two listings differ by
    // exactly that token and nothing else.
    let invocation = match crate::mcp::parse_mcp_args(&args.args, true) {
        Ok(crate::mcp::McpVerb::NoVerb) => {
            eprint!("{}", crate::mcp::mcp_parent_help("codeness"));
            std::process::exit(1);
        }
        Ok(crate::mcp::McpVerb::Help(verb)) => {
            let text = match verb {
                Some(verb) => crate::mcp::McpVerbSpec::find(verb)
                    .unwrap_or_else(|| unreachable!("Help only carries a found verb"))
                    .help_text("codeness"),
                None => crate::mcp::mcp_parent_help("codeness"),
            };
            print!("{text}");
            return Ok(());
        }
        Ok(crate::mcp::McpVerb::RustOnly { verb, rest }) => {
            let prefix = effective_policy_options()
                .map(|options| options.mcp_tool_prefix)
                .unwrap_or_default();
            return mcp_rust_only_command(&verb, &rest, shutdown, prefix);
        }
        Ok(crate::mcp::McpVerb::Invoke(invocation)) => invocation,
        Err(error) => {
            eprintln!("{}", error.message());
            std::process::exit(1);
        }
    };
    if invocation.verb == "serve" {
        return mcp_serve_command(&invocation);
    }
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    let options = effective_policy_options()?;
    let report =
        crate::mcp::run_mcp_verb_with_settings(&invocation, &cwd, options.settings.as_deref())?;
    crate::mcp::emit_cli_report(&report);
}

/// `mcp serve` — this CLI acting as an MCP server for another tool.
///
/// The two pre-flight arms of `mcpServeHandler` (`mcp.tsx:49-71`) are the only
/// work before the loop: a missing cwd is reported and exits 1, and any failure
/// starting the server is reported with legacy's wrapper text.
fn mcp_serve_command(invocation: &crate::mcp::McpInvocation) -> Result<()> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    if let Some(message) = crate::mcp::serve_cwd_error(&cwd) {
        eprintln!("{message}");
        std::process::exit(1);
    }
    // `-d/--debug` and `--verbose` are parsed, accepted, and deliberately not
    // threaded anywhere. Measured on the legacy server
    // (`.loop/r52-lanes/probe-debug-flags.sh`, one isolated config home per arm,
    // byte-compared stdouts):
    //   * no flags   → 81,075 bytes of stdout, nothing on stderr, no file
    //   * `-d`       → **byte-identical stdout**, plus
    //                  `$CLAUDE_CONFIG_DIR/debug/<session-uuid>.txt` (~5.9 KB)
    //   * `--verbose`→ byte-identical stdout, and NO file at all
    // So the only thing `-d` does on this path is open a debug-log sink, and
    // `--verbose` does nothing here whatever — its consumers are `-p` output
    // framing (`src/cli/print.ts:628`, `:787`, `:922`) and the TUI permission
    // dialog (`components/permissions/BashPermissionRequest/…:452`), neither of
    // which exists in a stdio MCP server. `entrypoints/mcp.ts:122-123` threads
    // both into the tool-call context, and `src/tools/**` reads `options.debug`
    // in exactly two places (that dialog, and `AgentTool/runAgent.ts:676-677`
    // forwarding it to a subagent) — so on legacy's own serve path they are
    // write-only too.
    //
    // Wiring the sink is NOT this verb's job: a CLI audit measured zero
    // consumers anywhere in this port for `--debug`, `--debug-to-stderr`,
    // `--debug-file` and `--mcp-debug`, so the debug logger is a port-wide
    // subsystem that does not exist yet. Filing it as a wiring request
    // (.loop/r52-lanes/LANE-18-mcp-serve.md, "Wiring requests") rather than
    // inventing a `serve`-only logger that would then differ from every other
    // entrypoint.
    let _ = (invocation.switched("debug"), invocation.switched("verbose"));
    // Legacy's `mcpServeHandler` runs `setup()` first
    // (`src/cli/handlers/mcp.tsx:63`). It is NOT reproduced, item by item, and
    // the reason is measured rather than assumed — see
    // [`crate::mcp::serve_setup_verdict`] for what each of setup()'s ~15 items
    // does and which of them has a consumer on the serve path at all.
    let tools = mcp_serve_tool_advertisement();
    if let Err(error) = crate::mcp::serve_stdio(&tools) {
        eprintln!("Error: Failed to start MCP server: {error:#}");
        std::process::exit(1);
    }
    Ok(())
}

/// The `tools/list` array `mcp serve` advertises.
///
/// The composition — which built-in pool, with or without `ToolSearch`, in what
/// order — lives in [`crate::mcp::serve_advertisement`] so it is unit-tested
/// next to the functions it selects between. An earlier revision had that body
/// here, where no test could reach it, which left the two load-bearing arguments
/// (`interactive: false`, and the gate comparison against
/// [`crate::mcp::ToolSearchMode::Standard`]) exactly as asserted-only as they
/// would have been with no code at all.
///
/// Both come from legacy: `startMCPServer` builds its tool context with
/// `isNonInteractiveSession: true` (`entrypoints/mcp.ts:121`), and
/// `getAllBaseTools()` adds `ToolSearchTool` under
/// `isToolSearchEnabledOptimistic()` (`src/tools.ts:249`), whose mode half is
/// `getToolSearchMode() != 'standard'` (`src/utils/toolSearch.ts:270`). The
/// `-p`/interactive path already does the same at `main.rs:4606`. Without the
/// gate `serve` advertised 19 tools where a clean-env legacy advertises 20, and
/// every `shouldDefer` tool was unreachable through it, since a client can only
/// discover deferred tools via `ToolSearch`. Measured on the real legacy CLI
/// (`.loop/r52-lanes/probe-toolsearch-gate.sh`): clean env → 20,
/// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS=1` → 19, `ENABLE_TOOL_SEARCH=false`
/// → 19. The count is env-dependent on BOTH sides, so the earlier "19 vs
/// legacy's 20" was a comparison across two different environments, not a
/// divergence — but the missing gate was real.
fn mcp_serve_tool_advertisement() -> Vec<serde_json::Value> {
    crate::mcp::serve_advertisement()
}

/// The Rust-only path-based verbs, plus the `mcp list <config>` form the same
/// fixture suite drives. These are NOT legacy surface: legacy derives its config
/// from the scopes and never accepts a path, and the output shapes (a
/// tab-separated TOOL listing, a JSON-ish `get` block) are this CLI's own.
///
/// They stay reachable because four pre-existing fixture files depend on them
/// (`tests/cli_fixture.rs:1557,1722,1755,1616,1629`, `tests/integration_main.rs:559`,
/// `tests/tools_mcp_preset_fixture.rs:232,296`). The discriminator for the four
/// legacy verbs that take a path here is a first positional ending in `.json`,
/// which is also what the interactive `/mcp add` handler already uses
/// ([`crate::commands::mcp_slash_text`]) and can never collide with a legacy
/// server name: `addMcpConfig` rejects every name containing a dot
/// (`config.ts:630`).
fn mcp_rust_only_command(
    verb: &str,
    rest: &[String],
    shutdown: &crate::lifecycle::ShutdownController,
    tool_prefix: crate::mcp::McpToolPrefix,
) -> Result<()> {
    match verb {
        "prompts" if rest.len() == 1 => return mcp_collection_command(&rest[0], false, shutdown),
        "resources" if rest.len() == 1 => return mcp_collection_command(&rest[0], true, shutdown),
        "prompt" if (3..=4).contains(&rest.len()) => {
            return mcp_request_command(rest, false, shutdown);
        }
        "resource" if rest.len() == 3 => return mcp_request_command(rest, true, shutdown),
        "list" if rest.len() == 1 => {}
        "get" if rest.len() == 2 => {
            println!("{}", mcp_get_server_text(&rest[0], &rest[1])?);
            return Ok(());
        }
        "add" if rest.len() >= 2 => return mcp_add_command(rest),
        "remove" if rest.len() == 2 => return mcp_remove_command(rest),
        other => bail!(
            "usage: codeness mcp list <config.json> | mcp prompts <config.json> | mcp resources <config.json> | mcp prompt <config.json> <SERVER> <NAME> [ARGS_JSON] | mcp resource <config.json> <SERVER> <URI> | mcp get <config.json> <NAME> | mcp add <config.json> <NAME> -- <COMMAND> [ARGS...] | mcp remove <config.json> <NAME> (unrecognised mcp invocation {other})"
        ),
    }
    let configs = crate::mcp::load_stdio_config(std::path::Path::new(&rest[0]))?;
    let mut registry = crate::mcp::McpRegistry::new();
    // Honour `--mcp-tool-prefix` so `mcp list` shows the names the model would
    // see, including any `_2`-qualified collision names.
    registry.set_tool_prefix(tool_prefix);
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let monitor_flag = std::sync::Arc::clone(&cancelled);
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let monitor_done = std::sync::Arc::clone(&done);
    let token = shutdown.cancellation_token();
    let monitor = std::thread::spawn(move || {
        while !monitor_done.load(std::sync::atomic::Ordering::Acquire) {
            if token.is_cancelled() {
                monitor_flag.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
    let discovery = (|| -> Result<()> {
        for config in configs {
            registry.register_cancelable(
                config.name.clone(),
                Box::new(crate::mcp::StdioMcpClient::connect(&config)?),
                &cancelled,
            )?;
        }
        Ok(())
    })();
    done.store(true, std::sync::atomic::Ordering::Release);
    let _ = monitor.join();
    discovery?;
    let mut definitions = registry.definitions();
    definitions.sort_by(|left, right| left.name.cmp(&right.name));
    for definition in definitions {
        println!(
            "{}\t{}\t{}",
            definition.server,
            definition.name,
            definition.description.unwrap_or_default()
        );
    }
    registry.close()?;
    Ok(())
}

fn mcp_collection_command(
    config_path: &str,
    resources: bool,
    shutdown: &crate::lifecycle::ShutdownController,
) -> Result<()> {
    let configs = crate::mcp::load_stdio_config(std::path::Path::new(config_path))?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let mut output = Vec::new();
    for config in configs {
        if shutdown.requested() {
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            bail!("MCP discovery cancelled");
        }
        let mut client = crate::mcp::StdioMcpClient::connect(&config)?;
        let items = (|| -> Result<Vec<serde_json::Value>> {
            crate::mcp::McpClient::initialize_cancelable(&mut client, &cancelled)?;
            if resources {
                crate::mcp::McpClient::list_resources_cancelable(&mut client, &cancelled)
            } else {
                crate::mcp::McpClient::list_prompts_cancelable(&mut client, &cancelled)
            }
        })()?;
        let close = crate::mcp::McpClient::close(&mut client);
        close?;
        output.push(if resources {
            serde_json::json!({"server": config.name, "resources": items})
        } else {
            serde_json::json!({"server": config.name, "prompts": items})
        });
    }
    println!("{}", crate::json::to_string_pretty_js(&output, 2)?);
    Ok(())
}

fn mcp_request_command(
    args: &[String],
    resource: bool,
    shutdown: &crate::lifecycle::ShutdownController,
) -> Result<()> {
    let config_path = args.first().context("MCP request requires a config path")?;
    let server_name = args.get(1).context("MCP request requires a server name")?;
    let target = args
        .get(2)
        .context("MCP request requires a prompt name or URI")?;
    let arguments = if resource {
        serde_json::json!({})
    } else if let Some(raw) = args.get(3) {
        let value: serde_json::Value =
            serde_json::from_str(raw).context("prompt arguments must be valid JSON")?;
        if !value.is_object() {
            bail!("prompt arguments must be a JSON object");
        }
        value
    } else {
        serde_json::json!({})
    };
    let configs = crate::mcp::load_stdio_config(std::path::Path::new(config_path))?;
    let config = configs
        .into_iter()
        .find(|config| config.name == *server_name)
        .with_context(|| format!("MCP server not found: {server_name}"))?;
    if shutdown.requested() {
        bail!("MCP request cancelled");
    }
    let mut client = crate::mcp::StdioMcpClient::connect(&config)?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    crate::mcp::McpClient::initialize_cancelable(&mut client, &cancelled)?;
    let value = if resource {
        crate::mcp::McpClient::read_resource_cancelable(&mut client, target, &cancelled)?
    } else {
        crate::mcp::McpClient::get_prompt_cancelable(&mut client, target, arguments, &cancelled)?
    };
    crate::mcp::McpClient::close(&mut client)?;
    println!("{}", crate::json::to_string_pretty_js(&value, 2)?);
    Ok(())
}

fn mcp_add_command(args: &[String]) -> Result<()> {
    println!("{}", mcp_add_server(args)?);
    Ok(())
}

/// Add a stdio MCP server and return the confirmation line. Shared by
/// `codeness mcp add` and the interactive `/mcp add` handler so both paths
/// mutate exactly the same config with the same validation.
pub fn mcp_add_server(args: &[String]) -> Result<String> {
    let config_path = args
        .first()
        .context("usage: codeness mcp add <config.json> <NAME> -- <COMMAND> [ARGS...]")?;
    let name = args
        .get(1)
        .context("MCP add requires a server name")?
        .clone();
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        bail!("MCP server name must be nonempty and contain no control characters");
    }
    // `addMcpConfig` (`src/services/mcp/config.ts:630-647`): the character
    // class first, then the Chrome reserved name. The computer-use reserved
    // name is gated on `feature('CHICAGO_MCP')` in legacy and is not checked
    // here because this build has no equivalent feature gate.
    if name
        .chars()
        .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
    {
        bail!(
            "Invalid name {name}. Names can only contain letters, numbers, hyphens, and underscores."
        );
    }
    if crate::chrome::is_claude_in_chrome_mcp_server(&name) {
        bail!("Cannot add MCP server \"{name}\": this name is reserved.");
    }
    // `--` separates the server name from the command only in the documented
    // position (`<config> <NAME> -- <COMMAND>`). Searching for it anywhere in
    // the tail treated a later `--` intended for the child command (for
    // example `node script.js -- --flag`) as the separator and replaced the
    // real command with `--flag`.
    let command_index = if args.get(2).map(String::as_str) == Some("--") {
        3
    } else {
        2
    };
    let command = args
        .get(command_index)
        .filter(|value| !value.is_empty() && *value != "--")
        .context("MCP add requires a stdio command; use `--` before the command")?
        .clone();
    let command_args = args[command_index + 1..].to_vec();
    let path = std::path::Path::new(config_path);
    let mut root = read_mcp_json(path)?;
    let servers = root
        .entry("mcpServers")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let servers = servers
        .as_object_mut()
        .context("MCP config mcpServers must be an object")?;
    if servers.contains_key(&name) {
        bail!("MCP server already exists: {name}");
    }
    servers.insert(
        name.clone(),
        serde_json::json!({
            "type": "stdio",
            "command": command,
            "args": command_args,
        }),
    );
    write_mcp_json(path, &root)?;
    Ok(format!(
        "Added stdio MCP server {name} to {}",
        path.display()
    ))
}

fn mcp_remove_command(args: &[String]) -> Result<()> {
    println!("{}", mcp_remove_server(args)?);
    Ok(())
}

/// Remove a named MCP server and return the confirmation line.
pub fn mcp_remove_server(args: &[String]) -> Result<String> {
    if args.len() != 2 {
        bail!("usage: codeness mcp remove <config.json> <NAME>");
    }
    let path = std::path::Path::new(&args[0]);
    let mut root = read_mcp_json(path)?;
    let servers = root
        .get_mut("mcpServers")
        .and_then(serde_json::Value::as_object_mut)
        .context("MCP config mcpServers must be an object")?;
    if servers.remove(&args[1]).is_none() {
        bail!("MCP server not found: {}", args[1]);
    }
    write_mcp_json(path, &root)?;
    Ok(format!(
        "Removed MCP server {} from {}",
        args[1],
        path.display()
    ))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn mcp_get_command(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: codeness mcp get <config.json> <NAME>");
    }
    println!("{}", mcp_get_server_text(&args[0], &args[1])?);
    Ok(())
}

/// Render one MCP server entry, redacted to non-secret fields.
pub fn mcp_get_server_text(config_path: &str, name: &str) -> Result<String> {
    let path = std::path::Path::new(config_path);
    let root = read_mcp_json(path)?;
    let server = root
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
        .and_then(|servers| servers.get(name))
        .context("MCP server not found")?;
    let object = server
        .as_object()
        .context("MCP server config must be an object")?;
    let mut summary = serde_json::Map::new();
    for key in ["type", "command", "args", "url"] {
        if let Some(value) = object.get(key) {
            summary.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(env) = object.get("env").and_then(serde_json::Value::as_object) {
        summary.insert(
            "env".into(),
            serde_json::Value::Array(env.keys().cloned().map(serde_json::Value::String).collect()),
        );
    }
    if let Some(headers) = object.get("headers").and_then(serde_json::Value::as_object) {
        summary.insert(
            "header_names".into(),
            serde_json::Value::Array(
                headers
                    .keys()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
    Ok(format!(
        "{name}:\n{}",
        crate::json::to_string_pretty_js(&summary, 2)?
    ))
}

fn read_mcp_json(path: &std::path::Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    let value = if path.exists() {
        serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(path)
                .with_context(|| format!("could not read MCP config {}", path.display()))?,
        )
        .with_context(|| format!("invalid MCP config JSON {}", path.display()))?
    } else {
        serde_json::json!({})
    };
    value
        .as_object()
        .cloned()
        .context("MCP config root must be a JSON object")
}

fn write_mcp_json(
    path: &std::path::Path,
    value: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let parent = path
        .parent()
        .context("MCP config path has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(
        &temporary,
        crate::json::to_string_pretty_js(value, 2)?.into_bytes(),
    )?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temporary, path)?;
        } else {
            return Err(error.into());
        }
    }
    Ok(())
}

fn plugin_command(args: &GenericArgs) -> Result<()> {
    // The verb grammar, help bytes and usage errors are the salvaged dead-lane
    // module (`rust/plugin_verb.rs`, ported from commander 13.1.0's actual
    // order, byte-verified against `.loop/r53-lanes/plugin-verb-probes.txt`).
    // This function is only the seam: it decides which stream a listing goes
    // to, which exit code follows, and which pre-existing action body a parsed
    // invocation hands off to. Action bodies are unchanged — the module owns
    // argv, not effects.
    //
    // The exit shape is the mcp precedent at `rust/commands.rs:617-635`
    // (`NoVerb` -> stderr + `exit(1)`, `Help` -> stdout), and `exit` here is
    // load-bearing rather than stylistic: commander writes the usage error and
    // exits 1 from inside its own dispatch, so the code is not a `Result`
    // value anything above could still decorate.
    use crate::plugin_grammar::plugin_verb::{Outcome, parse};
    // clap consumed the `plugin`/`plugins` token, so `args.args` already IS the
    // grammar's top-level argv (its own verb removed, like every level below —
    // see `parse_level`'s doc). Re-adding the consumed word shifts every case
    // by one token; that mistake is what made `plugin help` answer "unknown
    // command 'plugin'" during integration.
    match parse(&args.args) {
        Outcome::ShowHelp { path } => {
            print!("{}", plugin_verb_listing("codeness", &path));
            Ok(())
        }
        Outcome::ShowHelpOnError { path } => {
            eprint!("{}", plugin_verb_listing("codeness", &path));
            std::process::exit(1);
        }
        Outcome::Fail { node, error } => {
            eprintln!("{}", error.message_for(node));
            std::process::exit(1);
        }
        Outcome::Invoke(invocation) => run_plugin_verb(invocation),
    }
}

/// A whole listing for one node of the plugin tree. `parse` only ever returns
/// paths it resolved inside the table, so the fallback is a bug in this file,
/// not a user-reachable state — spelled as `unreachable!` for the same reason
/// the mcp dispatcher does (see `commands.rs` `Help only carries a found verb`).
///
/// Named `_verb_listing` rather than `plugin_listing` because this module
/// already has `pub fn plugin_listing(args)`, the `plugin list` ACTION that
/// several other surfaces call — a collision is a compile error, and renaming
/// the action would touch its interactive callers for no benefit.
fn plugin_verb_listing(program: &str, path: &[String]) -> String {
    crate::plugin_grammar::plugin_verb::help_text(program, path)
        .unwrap_or_else(|| unreachable!("plugin parser emitted a path outside its own table"))
}

/// Hand a parsed invocation to the action body that already implements it.
///
/// Each arm passes the tokens AFTER its verb (`Invocation::tail`), which is the
/// shape these bodies have always scanned; the parser has already enforced
/// arity, required arguments and option values, so the bodies' own
/// `usage: codeness plugin ...` bails are unreachable through this path and were
/// left in place for the interactive `/plugin` surface that calls them
/// directly.
fn run_plugin_verb(invocation: crate::plugin_grammar::plugin_verb::Invocation) -> Result<()> {
    use crate::plugin_grammar::plugin_verb::Invocation;
    let Invocation {
        tail, positionals, ..
    } = &invocation;
    match invocation.key().as_str() {
        "list" => plugin_list_command(tail),
        "install" => plugin_install_command(tail),
        "uninstall" => plugin_uninstall_command(tail),
        "enable" => plugin_toggle_command(tail, "enable"),
        "disable" => plugin_toggle_command(tail, "disable"),
        "update" => plugin_update_command(tail),
        "validate" => {
            // Arity is the parser's job (`missing required argument 'path'`);
            // the positional it validated is the path.
            let path = positionals.first().cloned().unwrap_or_else(|| {
                unreachable!("validate requires a positional the parser checked")
            });
            let report = plugin_validate_text(&path)?;
            println!("{report}");
            // `pluginValidateHandler` ends a failed validation with
            // `process.exit(1)` (`src/cli/handlers/plugins.ts:138-142`); the
            // report has already been printed, so the code is the whole signal.
            // A parse failure cannot happen here — the report is this file's
            // own JSON — so it keeps the success arm rather than inventing one.
            let valid = serde_json::from_str::<serde_json::Value>(&report)
                .ok()
                .and_then(|value| value.get("valid").and_then(serde_json::Value::as_bool))
                .unwrap_or(true);
            if !valid {
                std::process::exit(1);
            }
            Ok(())
        }
        key @ ("marketplace/add" | "marketplace/remove" | "marketplace/list"
        | "marketplace/update") => {
            // `marketplace_command` scans the tokens after the word
            // `marketplace`, so rebuild that shape. An alias (`rm`) arrives
            // already mapped to the verb NAME by the parser's gate, which is
            // what makes one arm cover both spellings.
            let verb = match key.rsplit_once('/') {
                Some((_, verb)) => verb,
                None => bail!("marketplace command key missing '/' separator: {}", key),
            };
            let mut argv = Vec::with_capacity(tail.len() + 1);
            argv.push(verb.to_owned());
            argv.extend(tail.iter().cloned());
            marketplace_command(&argv)
        }
        // Every other verb in the grammar table has an action body above. A new
        // verb added without one must say so plainly rather than fall through
        // to a listing.
        other => bail!(
            "codeness plugin {other} is accepted by the grammar but not implemented in the Rust CLI yet"
        ),
    }
}

/// `plugin validate <path>`, shared by `codeness plugin validate` and the
/// interactive `/plugin validate`.
///
/// Legacy picks the validator from the manifest kind before validating
/// anything: `detectManifestType` (`validatePlugin.ts:54-70`) keys off the file
/// name (`plugin.json` → plugin, `marketplace.json` → marketplace, anything
/// inside `.claude-plugin/` → plugin), a directory prefers
/// `.claude-plugin/marketplace.json` and only falls through to
/// `.claude-plugin/plugin.json` when the marketplace file is absent
/// (`validateManifest`, `:829-861`), and an unrecognized name is guessed from
/// the content — a `plugins` array means marketplace (`:870-901`).
///
/// The marketplace branch runs [`validate_marketplace_manifest_at`], the port
/// of `validateMarketplaceManifest`'s error and warning blocks
/// (`validatePlugin.ts:310-498`); the plugin branch runs
/// [`validate_plugin_manifest_at`], the port of `validatePluginManifest`
/// (`:132-305`). Both report legacy's `ValidationResult`: `success` as
/// `valid`, `filePath` resolved the way `path.resolve` does (`:137`) and each
/// diagnostic as `field: message` — the `error.path: error.message` spelling of
/// `src/cli/handlers/plugins.ts:81`.
///
/// Neither validator throws in legacy, so a manifest that fails to *load* is an
/// envelope too, not an `Err`: `validateMarketplaceManifest` reports the read,
/// JSON and schema refusals as `{success:false, errors:[…], warnings:[]}`
/// (`validatePlugin.ts:317-412`), and `pluginValidateHandler` only exits 1 on
/// `!success` (`src/cli/handlers/plugins.ts:130-142`). A directory holding
/// neither manifest is answered the same way (`:849-860`), so the only `Err`
/// this function can still return is a failure to serialize its own report.
pub fn plugin_validate_text(path: &str) -> Result<String> {
    match validate_target(std::path::Path::new(path)) {
        ValidateTarget::Marketplace(manifest) => {
            let manifest_path = absolute_manifest_path(&manifest);
            let (errors, warnings) = validate_marketplace_manifest_at(&manifest_path);
            plugin_validate_result("marketplace", manifest_path, errors, warnings)
        }
        ValidateTarget::Plugin(manifest) => {
            let manifest_path = absolute_manifest_path(&manifest);
            let (errors, warnings) = validate_plugin_manifest_at(&manifest_path);
            plugin_validate_result("plugin", manifest_path, errors, warnings)
        }
        // `fileType` is `plugin` and `filePath` the directory itself — legacy
        // never names a manifest it did not find (`validatePlugin.ts:849-860`).
        ValidateTarget::NoManifestDirectory(directory) => plugin_validate_result(
            "plugin",
            absolute_manifest_path(&directory),
            vec![format!("directory: {NO_MANIFEST_IN_DIRECTORY}")],
            Vec::new(),
        ),
    }
}

/// Legacy's `ValidationResult` fields as the pretty JSON both validate surfaces
/// print (`src/cli/handlers/plugins.ts:73-111` reads `success`, `errors`,
/// `warnings`, `filePath` and `fileType`): `success` is `errors.is_empty()`, and
/// the key order is the envelope order this port already shipped, pinned
/// byte-for-byte by the success tests.
fn plugin_validate_result(
    file_type: &str,
    file_path: std::path::PathBuf,
    errors: Vec<String>,
    warnings: Vec<String>,
) -> Result<String> {
    Ok(crate::json::to_string_pretty_js(
        &serde_json::json!({
            "valid": errors.is_empty(),
            "fileType": file_type,
            "filePath": file_path,
            "errors": errors,
            "warnings": warnings,
        }),
        2,
    )?)
}

/// `path.resolve(filePath)` (`validatePlugin.ts:137`): absolute and
/// dot-normalized, without touching the filesystem — which matters because the
/// read-failure arms still report the path of a file that does not exist.
fn absolute_manifest_path(path: &std::path::Path) -> std::path::PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Fields `validatePlugin.ts:24-30` calls marketplace-only: they belong in a
/// `marketplace.json` entry, and the load path strips them silently, so
/// `validate` warns and removes them before the strict schema pass (`:211-242`).
const MARKETPLACE_ONLY_MANIFEST_FIELDS: [&str; 5] = ["category", "source", "tags", "strict", "id"];

/// `validatePluginManifest` (`validatePlugin.ts:132-305`) for an already
/// resolved manifest path, returning legacy's `errors` and `warnings` as the
/// `field: message` strings the envelope carries.
///
/// The stages are legacy's, in its order:
/// 1. a directory or unreadable file is the `file` error (`:140-162`);
/// 2. an unparseable document is the `json` error (`:164-177`);
/// 3. `commands`/`agents`/`skills` string entries are checked for `..`
///    (`:179-215`), which survives a failing schema;
/// 4. marketplace-only keys warn and are stripped (`:217-242`);
/// 5. the strict schema pass (`:245-251`), i.e.
///    [`crate::plugins::validate_manifest_value_strict`], whose root-path
///    issues render as `root` (`formatZodErrors`, `:75-81`);
/// 6. only when the schema passed, the four author-facing warnings for a
///    non-kebab name, and a missing version, description or author
///    (`:254-302`).
fn validate_plugin_manifest_at(manifest: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let content = match read_manifest_text(manifest) {
        Ok(content) => content,
        Err(message) => return (vec![format!("file: {message}")], warnings),
    };
    let parsed: serde_json::Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![format!("json: Invalid JSON syntax: {error}")],
                warnings,
            );
        }
    };

    if let Some(object) = parsed.as_object() {
        // `Array.isArray(x) ? x : [x]`, and the guard legacy writes as
        // `if (obj.commands)`: only string entries can carry a traversal.
        for field in ["commands", "agents", "skills"] {
            let Some(value) = object.get(field).filter(|value| js_truthy(value)) else {
                continue;
            };
            let entries: &[serde_json::Value] = match value {
                serde_json::Value::Array(items) => items.as_slice(),
                other => std::slice::from_ref(other),
            };
            for (index, entry) in entries.iter().enumerate() {
                if let serde_json::Value::String(text) = entry
                    && text.contains("..")
                {
                    errors.push(format!(
                        "{field}[{index}]: Path contains \"..\" which could be a path traversal attempt: {text}"
                    ));
                }
            }
        }
    }

    // Warnings first, then strip, so `.strict()` does not report the same keys
    // a second time as unrecognized (`validatePlugin.ts:217-242`).
    let mut to_validate = serde_json::Map::new();
    if let Some(object) = parsed.as_object() {
        for (key, value) in object {
            if MARKETPLACE_ONLY_MANIFEST_FIELDS.contains(&key.as_str()) {
                warnings.push(format!(
                    "{key}: Field '{key}' belongs in the marketplace entry (marketplace.json), \
                     not plugin.json. It's harmless here but unused — Claude Code ignores it at \
                     load time."
                ));
            } else {
                to_validate.insert(key.clone(), value.clone());
            }
        }
    }
    let stripped = if parsed.is_object() {
        serde_json::Value::Object(to_validate)
    } else {
        parsed.clone()
    };
    let issues = crate::plugins::validate_manifest_value_strict(&stripped);
    errors.extend(issues.iter().map(render_manifest_issue));

    if issues.is_empty()
        && let Some(object) = parsed.as_object()
    {
        let name = object
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if !is_kebab_case_name(name) {
            warnings.push(format!(
                "name: Plugin name \"{name}\" is not kebab-case. Claude Code accepts it, but the \
                 Claude.ai marketplace sync requires kebab-case (lowercase letters, digits, and \
                 hyphens only, e.g., \"my-plugin\")."
            ));
        }
        if optional_manifest_string(object.get("version")) {
            warnings.push(
                "version: No version specified. Consider adding a version following semver (e.g., \"1.0.0\")"
                    .to_owned(),
            );
        }
        if optional_manifest_string(object.get("description")) {
            warnings.push(
                "description: No description provided. Adding a description helps users understand what your plugin does"
                    .to_owned(),
            );
        }
        if object.get("author").is_none() {
            warnings.push(
                "author: No author information provided. Consider adding author details for plugin attribution"
                    .to_owned(),
            );
        }
    }
    (errors, warnings)
}

/// `readFile(absolutePath, { encoding: 'utf-8' })` and its failure arms
/// (`validatePlugin.ts:137-157`, `:317-337`): `Ok` with the decoded text, or
/// legacy's `file` message. Node decodes with replacement, so invalid UTF-8 is
/// not a read error here either — it falls through to the `json` arm.
fn read_manifest_text(manifest: &std::path::Path) -> std::result::Result<String, String> {
    if manifest.is_dir() {
        return Err(format!("Path is not a file: {}", manifest.display()));
    }
    match std::fs::read(manifest) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) => Err(match error.kind() {
            std::io::ErrorKind::NotFound => format!("File not found: {}", manifest.display()),
            _ => format!("Failed to read file: {error}"),
        }),
    }
}

/// `validateMarketplaceManifest` (`validatePlugin.ts:310-498`) for an already
/// resolved manifest path, in legacy's order and spelling:
/// 1. the read arms (`:319-338`) — `file: File not found: <abs>`,
///    `file: Path is not a file: <abs>` or `file: Failed to read file: …`;
/// 2. the JSON arm (`:340-356`) — `json: Invalid JSON syntax: <detail>`;
/// 3. the strict schema gate (`:397-412`). The loader
///    ([`crate::plugins::load_marketplace_manifest`]) is still the schema
///    authority, since it is the Rust port of `parseFileWithSchema`'s refusal
///    (`marketplaceManager.ts:1372-1406`); only its message is re-spelled into
///    legacy's `field: message` form by
///    [`legacy_marketplace_schema_error`] where that field is known;
/// 4. the duplicate-name and author-facing diagnostics of a document that
///    loaded ([`crate::plugins::validate_marketplace`]).
fn validate_marketplace_manifest_at(manifest: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let content = match read_manifest_text(manifest) {
        Ok(content) => content,
        Err(message) => return (vec![format!("file: {message}")], Vec::new()),
    };
    let document: serde_json::Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(error) => {
            return (
                vec![format!("json: Invalid JSON syntax: {error}")],
                Vec::new(),
            );
        }
    };
    let manifest = match crate::plugins::load_marketplace_manifest(manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            let rendered = error
                .chain()
                .last()
                .map(|leaf| leaf.to_string())
                .and_then(|leaf| legacy_marketplace_schema_error(&document, &leaf))
                .unwrap_or_else(|| {
                    // Unmapped loader refusals keep their text but must still
                    // name the file legacy would have validated; `{:#}` already
                    // carries the prefix on the paths that add it, so only add
                    // it when it is missing.
                    let chain = format!("{error:#}");
                    if chain.starts_with("invalid marketplace manifest ") {
                        chain
                    } else {
                        format!(
                            "invalid marketplace manifest {}: {chain}",
                            manifest.display()
                        )
                    }
                });
            return (vec![rendered], Vec::new());
        }
    };
    let diagnostics = crate::plugins::validate_marketplace(&manifest);
    let rendered = |severity: crate::plugins::PluginDiagnosticSeverity| {
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == severity)
            .map(|diagnostic| format!("{}: {}", diagnostic.field, diagnostic.message))
            .collect::<Vec<_>>()
    };
    (
        rendered(crate::plugins::PluginDiagnosticSeverity::Error),
        rendered(crate::plugins::PluginDiagnosticSeverity::Warning),
    )
}

/// Index of the first `plugins` entry (object form) the predicate accepts —
/// the `<i>` of legacy's `plugins.<i>.<field>` path in `formatZodErrors`
/// (`validatePlugin.ts:75-81`).
fn first_plugin_index(
    document: &serde_json::Value,
    predicate: impl Fn(&serde_json::Map<String, serde_json::Value>) -> bool,
) -> Option<usize> {
    document
        .get("plugins")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.as_object().is_some_and(|object| predicate(object)))
        .map(|(index, _)| index)
}

/// Legacy's `field: message` spelling for the loader refusals whose field the
/// strict marketplace schema would name (`validatePlugin.ts:75-81`,
/// `:403-408`), or `None` to keep the loader's own text.
///
/// Only the field *prefix* is claimed: the loader's wording stays, so anything
/// whose legacy field cannot be derived (dependency schema refusals, whose
/// legacy message the port never reproduced) is returned unchanged by the
/// caller.
fn legacy_marketplace_schema_error(document: &serde_json::Value, message: &str) -> Option<String> {
    let rendered = match message {
        "marketplace manifest must be a JSON object" => format!("root: {message}"),
        "marketplace manifest requires a name" => format!("name: {message}"),
        "marketplace manifest requires a plugins array" => format!("plugins: {message}"),
        "marketplace plugin entry must be an object" => {
            let index = document
                .get("plugins")
                .and_then(serde_json::Value::as_array)
                .and_then(|plugins| plugins.iter().position(|entry| !entry.is_object()))
                .unwrap_or(0);
            format!("plugins.{index}: {message}")
        }
        "marketplace plugin entry requires a name" => {
            let index = first_plugin_index(document, |object| {
                object
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|name| name.trim().is_empty())
            })
            .unwrap_or(0);
            format!("plugins.{index}.name: {message}")
        }
        // The entry-name refine (`schemas.ts:1254-1285`), reported at
        // `plugins.<i>.name` by both validators.
        other if other.starts_with("Plugin name cannot contain spaces") => {
            let index = first_plugin_index(document, |object| {
                object
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| name.contains(' '))
            })
            .unwrap_or(0);
            format!("plugins.{index}.name: {other}")
        }
        other if other.ends_with("requires a source") => {
            let index = first_plugin_index(document, |object| {
                !object.contains_key("source")
                    && object
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|name| !name.trim().is_empty())
            })
            .unwrap_or(0);
            format!("plugins.{index}.source: {other}")
        }
        // The marketplace-name refines (`schemas.ts:216-246`) are `name` issues.
        other if other.starts_with("Marketplace ") => format!("name: {other}"),
        // `Invalid schema: <file> plugins.<i>.<field>: <zod message>` already
        // carries legacy's path; drop the load-path wrapper around it.
        other => match other.strip_prefix("Invalid schema: ") {
            Some(rest) => {
                let (_, field_and_message) = rest.rsplit_once(" plugins.")?;
                format!("plugins.{field_and_message}")
            }
            None => return None,
        },
    };
    Some(rendered)
}

fn render_manifest_issue(issue: &crate::plugins::ManifestIssue) -> String {
    if issue.path.is_empty() {
        format!("root: {}", issue.message)
    } else {
        format!("{}: {}", issue.path, issue.message)
    }
}

/// `if (obj.commands)` and friends: JS truthiness of the raw JSON value.
fn js_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
    }
}

/// `/^[a-z0-9]+(-[a-z0-9]+)*$/` (`validatePlugin.ts:262`).
fn is_kebab_case_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// The "missing" test for `version` and `description` after the schema:
/// `!manifest.version` is `undefined` or `""` for a schema-valid document.
fn optional_manifest_string(value: Option<&serde_json::Value>) -> bool {
    value
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
}

/// Legacy's `directory` arm message, spelled once so the envelope and the
/// test pin the same text (`validatePlugin.ts:849-860`).
const NO_MANIFEST_IN_DIRECTORY: &str = "No manifest found in directory. Expected \
     .claude-plugin/marketplace.json or .claude-plugin/plugin.json";

/// Which validator the path selects, and the manifest file it reads, mirroring
/// `validateManifest`'s dispatch (`validatePlugin.ts:814-903`).
enum ValidateTarget {
    Marketplace(std::path::PathBuf),
    Plugin(std::path::PathBuf),
    /// A directory with neither manifest. Legacy looks for
    /// `.claude-plugin/marketplace.json`, falls through to
    /// `.claude-plugin/plugin.json` only while the failure is ENOENT, and
    /// answers `{success:false, fileType:'plugin', filePath:<directory>}`
    /// when both are missing (`:829-861`).
    NoManifestDirectory(std::path::PathBuf),
}

fn validate_target(target: &std::path::Path) -> ValidateTarget {
    if target.is_dir() {
        // `exists` rather than `is_file`: a `marketplace.json` that is itself a
        // directory is legacy's EISDIR arm, not an absence to fall through.
        let marketplace = target.join(".claude-plugin").join("marketplace.json");
        if marketplace.exists() {
            return ValidateTarget::Marketplace(marketplace);
        }
        let plugin = target.join(".claude-plugin").join("plugin.json");
        if plugin.exists() {
            return ValidateTarget::Plugin(plugin);
        }
        return ValidateTarget::NoManifestDirectory(target.to_path_buf());
    }
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if name == "marketplace.json" {
        return ValidateTarget::Marketplace(target.to_path_buf());
    }
    if name == "plugin.json"
        || target
            .parent()
            .and_then(std::path::Path::file_name)
            .and_then(|value| value.to_str())
            == Some(".claude-plugin")
    {
        return ValidateTarget::Plugin(target.to_path_buf());
    }
    // `unknown` file names are guessed from the content (`:870-901`); an
    // unreadable file takes the plugin branch, whose read arm names it.
    let Ok(content) = std::fs::read(target) else {
        return ValidateTarget::Plugin(target.to_path_buf());
    };
    let content = String::from_utf8_lossy(&content);
    if serde_json::from_str::<serde_json::Value>(&content)
        .ok()
        .and_then(|value| value.get("plugins").map(serde_json::Value::is_array))
        .unwrap_or(false)
    {
        ValidateTarget::Marketplace(target.to_path_buf())
    } else {
        ValidateTarget::Plugin(target.to_path_buf())
    }
}

fn plugin_install_command(args: &[String]) -> Result<()> {
    let identifier = plugin_identifier_from(args);
    // Legacy prints the prelude before running the op and the `✔ ` tick on the
    // result line (`pluginCliCommands.ts:109-118`). Scope/cowork validation
    // runs in the handler, i.e. before the prelude (`plugins.ts:672-685`), so
    // a usage error must not print it. The prelude is reported from inside
    // `plugin_install_text_at_with_prelude` once that validation has passed,
    // which keeps it ahead of every install operation and still prints it for
    // a failing install.
    let prelude_line = |identifier: &str| println!("Installing plugin \"{identifier}\"...");
    let mut prelude_printed = false;
    let result = plugin_install_text_with_prelude(args, &mut |identifier: &str| {
        prelude_line(identifier);
        prelude_printed = true;
    });
    match result {
        Ok(message) => {
            println!("✔ {message}");
            Ok(())
        }
        Err(error) => {
            // Failures raised before the callback (config home, cwd) are not
            // usage errors either; legacy prints the prelude for them too.
            if !prelude_printed && error.downcast_ref::<PluginCliUsageError>().is_none() {
                if let Some(identifier) = identifier.as_deref() {
                    prelude_line(identifier);
                }
            }
            plugin_action_error("install", identifier.as_deref(), error)
        }
    }
}

/// Install a plugin from a configured marketplace and return the confirmation
/// line. Shared by `codeness plugin install` and the interactive `/plugin`.
pub fn plugin_install_text(args: &[String]) -> Result<String> {
    let config_home = plugin_config_home()?;
    plugin_install_text_in(&config_home, args)
}

/// [`plugin_install_text`] with a prelude callback for the CLI wrapper.
///
/// Legacy prints `Installing plugin "<id>"...` before `installPluginOp` runs
/// (`pluginCliCommands.ts:109-118`) but after the handler's scope validation
/// (`src/cli/handlers/plugins.ts:672-685`). The callback fires once
/// `--scope`/`--cowork` has been checked — before any install work, and never
/// on a usage error.
fn plugin_install_text_with_prelude(
    args: &[String],
    prelude: &mut dyn FnMut(&str),
) -> Result<String> {
    let config_home = plugin_config_home()?;
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    plugin_install_text_at_with_prelude(&config_home, &cwd, args, prelude)
}

/// Same, with the config home supplied (see [`plugin_toggle_text_in`]).
pub fn plugin_install_text_in(config_home: &std::path::Path, args: &[String]) -> Result<String> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    plugin_install_text_at(config_home, &cwd, args)
}

/// [`plugin_install_text_in`] with the working directory supplied, because
/// `--scope project|local` writes `{cwd}/.claude/settings.json` /
/// `settings.local.json` and records `projectPath` (`getProjectPathForScope`,
/// `pluginOperations.ts:114-116`). The `_in` form resolves the process cwd; the
/// `_at` form is what the black-box fixture uses so no test has to change the
/// test binary's cwd.
pub fn plugin_install_text_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[String],
) -> Result<String> {
    plugin_install_text_at_with_prelude(config_home, cwd, args, &mut |_| {})
}

/// The install body; `prelude` runs after scope/cowork validation and before
/// the first install operation (see [`plugin_install_text_with_prelude`]).
fn plugin_install_text_at_with_prelude(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[String],
    prelude: &mut dyn FnMut(&str),
) -> Result<String> {
    let args = plugin_positional_first(args, &["--scope", "-s"]);
    let identifier = args
        .first()
        .context("usage: codeness plugin install <PLUGIN[@MARKETPLACE]>")?;
    let (scope_value, cowork) = plugin_scope_options(&args, 1, "install")?;
    // Legacy's handler order (`plugins.ts:672-685`): `--cowork` is compared
    // against the *raw* scope before scope validation, so `--cowork --scope
    // bogus` reports the cowork conflict rather than the invalid scope.
    if cowork && scope_value != "user" {
        return Err(plugin_usage_error(
            "--cowork can only be used with user scope",
        ));
    }
    let scope = installable_scope(&scope_value)?;
    // Past this point every failure is an operation failure, not a usage
    // error, so the prelude is already owed.
    prelude(identifier);
    let (plugin_name, marketplace_name) = match identifier.split_once('@') {
        Some((plugin, marketplace)) if !plugin.is_empty() && !marketplace.is_empty() => {
            (plugin.to_owned(), marketplace.to_owned())
        }
        _ => resolve_unqualified_plugin_in(config_home, identifier)?,
    };
    validate_marketplace_name(&plugin_name)?;
    validate_marketplace_name(&marketplace_name)?;
    // The config home — the root `crate::plugins` derives every layout decision
    // from — is what `install_local_plugin` needs. Going through
    // `crate::plugins` for the content path is the whole point: the layout is
    // `{pluginsDir}/cache/{marketplace}/{plugin}/{version}`
    // (`pluginLoader.ts:139-166`) and the orphan sweep walks those same three
    // levels (`cacheUtils.ts:96-112`), so anything that wrote a private path
    // here would either never be reaped or be reaped while live. The
    // marketplace list is the same reader the session's own activation path
    // uses, so an entry the session can resolve is an entry install can too.
    let project_path = project_path_for_scope(scope, cwd);
    // `resolveDependencyClosure` skips dependencies already enabled at this
    // scope (`dependencyResolver.ts:104-106`), and the install message counts
    // only the closure minus the root (`pluginInstallationHelpers.ts:477-479`).
    // Snapshotting the pre-install enable map is what lets the port count the
    // same set even though its DFS re-registers an already-enabled dependency
    // instead of pruning it.
    let previously_enabled = plugin_enabled_map(config_home, cwd, scope);
    let previously_enabled: std::collections::BTreeSet<String> = previously_enabled
        .into_iter()
        .filter(|(_, value)| value.as_bool() == Some(true) || value.is_array())
        .map(|(id, _)| id)
        .collect();
    let mut visiting = std::collections::BTreeSet::new();
    let mut enabled = Vec::new();
    let mut created = Vec::new();
    let marketplaces = crate::plugins::read_known_marketplaces(config_home)?;
    if let Err(error) = install_local_plugin(
        config_home,
        &plugin_name,
        &marketplace_name,
        scope,
        project_path.as_deref(),
        &marketplaces,
        &mut visiting,
        &mut enabled,
        &mut created,
    ) {
        for path in created.into_iter().rev() {
            let _ = std::fs::remove_dir_all(path);
        }
        return Err(error);
    }
    write_plugin_enabled_at(config_home, cwd, scope, &enabled, true)?;
    // Legacy's message body is `pluginId` — `entry.name@marketplace`, i.e. the
    // resolved id rather than the typed identifier — and the scope suffix is
    // unconditional, user scope included (`pluginOperations.ts:413`). The
    // `depNote` tail counts the closure minus the root
    // (`pluginInstallationHelpers.ts:477-479`), i.e. every dependency this
    // install newly enabled.
    let root_id = format!("{plugin_name}@{marketplace_name}");
    let installed_dependencies = enabled
        .iter()
        .filter(|id| **id != root_id && !previously_enabled.contains(*id))
        .count();
    Ok(format!(
        "Successfully installed plugin: {plugin_name}@{marketplace_name} (scope: {}){}",
        scope.as_str(),
        crate::plugins::dependency_count_suffix(installed_dependencies)
    ))
}

/// Commander accepts options before positionals (`plugin install --scope
/// project demo`), while these action bodies scan the identifier at index 0
/// and options after it. Move every positional to the front, preserving the
/// order of the remaining tokens, so both spellings reach one scanner.
///
/// `value_options` names the options whose following token is a value; those
/// tokens must not be mistaken for positionals.
fn plugin_positional_first(args: &[String], value_options: &[&str]) -> Vec<String> {
    let mut positionals = Vec::new();
    let mut options = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let token = args[index].as_str();
        if value_options.contains(&token) {
            options.push(token.to_owned());
            if let Some(value) = args.get(index + 1) {
                options.push(value.clone());
            }
            index += 2;
            continue;
        }
        if token.starts_with('-') {
            options.push(token.to_owned());
        } else {
            positionals.push(token.to_owned());
        }
        index += 1;
    }
    positionals.extend(options);
    positionals
}

/// Parse `--scope/-s` and `--cowork` out of a verb's tail.
///
/// The commander grammar validates option *values* before the action body runs
/// (`error: option '-s, --scope <scope>' argument missing`), but the parsed
/// values are not threaded into these action bodies: `/plugin` calls them with
/// raw argv too. Scanning here keeps both entry points on one parser and adds
/// the short/`=` spellings commander accepts.
fn plugin_scope_options(args: &[String], start: usize, verb: &str) -> Result<(String, bool)> {
    let mut scope = "user".to_owned();
    let mut cowork = false;
    let mut index = start;
    while index < args.len() {
        match args[index].as_str() {
            "--cowork" => cowork = true,
            "--scope" | "-s" => {
                index += 1;
                scope = args
                    .get(index)
                    .map(String::clone)
                    .context("--scope requires a value")?;
            }
            value if value.starts_with("--scope=") => {
                scope = value["--scope=".len()..].to_owned();
            }
            value if value.starts_with("-s=") => {
                scope = value["-s=".len()..].to_owned();
            }
            value => bail!("unknown plugin {verb} option: {value}"),
        }
        index += 1;
    }
    Ok((scope, cowork))
}

/// A scope/cowork validation failure whose text legacy prints verbatim through
/// `cliError` (`src/cli/exit.ts:17-23`) instead of passing through the
/// `✘ Failed to …` wrapper. Typed so the command wrappers can tell the two
/// apart without matching message text.
#[derive(Debug)]
struct PluginCliUsageError(String);

impl std::fmt::Display for PluginCliUsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for PluginCliUsageError {}

fn plugin_usage_error(message: impl Into<String>) -> anyhow::Error {
    PluginCliUsageError(message.into()).into()
}

/// `handlePluginCommandError` (`pluginCliCommands.ts:63-87`): scope/cowork
/// validation prints raw `cliError` text, every other failure is wrapped as
/// `✘ Failed to <operation> plugin "<id>": <message>` with rc 1.
fn plugin_action_error(
    operation: &str,
    identifier: Option<&str>,
    error: anyhow::Error,
) -> Result<()> {
    if let Some(usage) = error.downcast_ref::<PluginCliUsageError>() {
        plugin_cli_error(&usage.0);
    }
    let message = match identifier {
        Some(identifier) => {
            format!("✘ Failed to {operation} plugin \"{identifier}\": {error}")
        }
        None if operation == "disable all" => format!("✘ Failed to disable all plugins: {error}"),
        None => format!("✘ Failed to {operation} plugins: {error}"),
    };
    plugin_cli_error(&message)
}

/// The typed plugin identifier from a verb tail, with the option/positional
/// order normalised (see [`plugin_positional_first`]).
fn plugin_identifier_from(args: &[String]) -> Option<String> {
    plugin_positional_first(args, &["--scope", "-s"])
        .into_iter()
        .find(|argument| !argument.starts_with('-'))
}

/// `assertInstallableScope` (`pluginOperations.ts:90-98`) with the message
/// `pluginInstallHandler` prints (`plugins.ts:677-685`): no quotes around the
/// value, and a trailing period.
fn installable_scope(value: &str) -> Result<crate::plugins::PluginScope> {
    match value {
        "user" => Ok(crate::plugins::PluginScope::User),
        "project" => Ok(crate::plugins::PluginScope::Project),
        "local" => Ok(crate::plugins::PluginScope::Local),
        other => Err(plugin_usage_error(format!(
            "Invalid scope: {other}. Must be one of: user, project, local."
        ))),
    }
}

/// `pluginEnableHandler` / `pluginDisableHandler`'s scope gate
/// (`plugins.ts:744-753`, `:810-824`): the quoted value, `Valid scopes:` and
/// `user, project, local` — no `managed`, no trailing period. Install and
/// uninstall print a different sentence for the same condition, so the two
/// validators stay separate on purpose.
fn toggle_scope(value: &str) -> Result<crate::plugins::PluginScope> {
    match value {
        "user" => Ok(crate::plugins::PluginScope::User),
        "project" => Ok(crate::plugins::PluginScope::Project),
        "local" => Ok(crate::plugins::PluginScope::Local),
        other => Err(plugin_usage_error(format!(
            "Invalid scope \"{other}\". Valid scopes: user, project, local"
        ))),
    }
}

/// `VALID_UPDATE_SCOPES` (`pluginOperations.ts:76-81`) with
/// `pluginUpdateHandler`'s message (`plugins.ts:867-869`): quoted value and no
/// trailing period.
fn update_scope(value: &str) -> Result<crate::plugins::PluginScope> {
    match value {
        "user" => Ok(crate::plugins::PluginScope::User),
        "project" => Ok(crate::plugins::PluginScope::Project),
        "local" => Ok(crate::plugins::PluginScope::Local),
        "managed" => Ok(crate::plugins::PluginScope::Managed),
        other => Err(plugin_usage_error(format!(
            "Invalid scope \"{other}\". Valid scopes: user, project, local, managed"
        ))),
    }
}

/// `getProjectPathForScope` (`pluginOperations.ts:114-116`): project/local
/// installs are keyed by the original working directory, user/managed are not.
fn project_path_for_scope(
    scope: crate::plugins::PluginScope,
    cwd: &std::path::Path,
) -> Option<std::path::PathBuf> {
    matches!(
        scope,
        crate::plugins::PluginScope::Project | crate::plugins::PluginScope::Local
    )
    .then(|| cwd.to_path_buf())
}

fn plugin_settings_paths(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
) -> crate::config::SettingsPaths {
    let mut paths = crate::config::SettingsPaths::for_default_dir(config_home);
    paths.cwd = cwd.to_path_buf();
    paths
}

fn plugin_setting_source(
    scope: crate::plugins::PluginScope,
) -> Option<crate::config::SettingSource> {
    match scope {
        crate::plugins::PluginScope::Project => Some(crate::config::SettingSource::Project),
        crate::plugins::PluginScope::Local => Some(crate::config::SettingSource::Local),
        _ => None,
    }
}

/// `scopeToSettingSource` writes (`pluginIdentifier.ts:104-112`): user goes to
/// this CLI's `config.json` enable-state map, project/local to the editable
/// settings files under the cwd.
fn write_plugin_enabled_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    scope: crate::plugins::PluginScope,
    plugin_ids: &[String],
    enabled: bool,
) -> Result<()> {
    if plugin_ids.is_empty() {
        return Ok(());
    }
    if scope == crate::plugins::PluginScope::User {
        return update_enabled_plugins_in(config_home, |current| {
            for id in plugin_ids {
                current.insert(id.clone(), serde_json::Value::Bool(enabled));
            }
        });
    }
    let source = plugin_setting_source(scope)
        .context("managed scope cannot be written by a plugin command")?;
    let mut enabled_plugins = serde_json::Map::new();
    for id in plugin_ids {
        enabled_plugins.insert(id.clone(), serde_json::Value::Bool(enabled));
    }
    let paths = plugin_settings_paths(config_home, cwd);
    crate::config::update_settings_for_source(
        &paths,
        source,
        &serde_json::json!({ "enabledPlugins": enabled_plugins }),
    )
}

/// The `enabledPlugins` map one scope's writable settings document holds.
fn plugin_enabled_map(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    scope: crate::plugins::PluginScope,
) -> serde_json::Map<String, serde_json::Value> {
    let path = match scope {
        crate::plugins::PluginScope::User => config_home.join("config.json"),
        crate::plugins::PluginScope::Project => cwd.join(".claude").join("settings.json"),
        crate::plugins::PluginScope::Local => cwd.join(".claude").join("settings.local.json"),
        crate::plugins::PluginScope::Managed => return serde_json::Map::new(),
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return serde_json::Map::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return serde_json::Map::new();
    };
    value
        .get("enabledPlugins")
        .or_else(|| value.get("enabled_plugins"))
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `getSettingsForSource('policySettings')`'s `enabledPlugins` map.
///
/// `getPluginEditableScopes` walks `policySettings` first
/// (`pluginStartupCheck.ts:112-152`), so a managed-enabled plugin is part of
/// the `--all` set even though that file is not user-editable. The read goes
/// through the same policy chain every other surface uses
/// (`local_policy_sources` + `select_policy_settings`), so MDM, the managed
/// file and the remote cache all resolve exactly as they do at startup.
fn managed_plugin_enabled_map(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
) -> serde_json::Map<String, serde_json::Value> {
    let paths = plugin_settings_paths(config_home, cwd);
    let sources = crate::config::local_policy_sources(&paths);
    let (settings, _) = crate::config::select_policy_settings(&sources);
    settings
        .and_then(|settings| {
            settings
                .get("enabledPlugins")
                .or_else(|| settings.get("enabled_plugins"))
                .and_then(serde_json::Value::as_object)
                .cloned()
        })
        .unwrap_or_default()
}

/// `findPluginInSettings` (`pluginOperations.ts:180-201`): most specific scope
/// first, exact id when the user typed `name@marketplace`, prefix otherwise.
fn find_plugin_in_settings(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    plugin: &str,
) -> Option<(String, crate::plugins::PluginScope)> {
    let has_marketplace = plugin.contains('@');
    let prefix = format!("{plugin}@");
    for scope in [
        crate::plugins::PluginScope::Local,
        crate::plugins::PluginScope::Project,
        crate::plugins::PluginScope::User,
    ] {
        let enabled = plugin_enabled_map(config_home, cwd, scope);
        for key in enabled.keys() {
            if if has_marketplace {
                key == plugin
            } else {
                key.starts_with(&prefix)
            } {
                return Some((key.clone(), scope));
            }
        }
    }
    None
}

/// `getPluginEditableScopes().has(pluginId)` (`pluginStartupCheck.ts:96-158`)
/// for the merged editable state: `user` then `project` then `local` override
/// each other, only a boolean `true` enables and only `false` disables, and any
/// other value (an array, a future version string) is ignored. Ids without an
/// `@` are skipped by legacy too, and a resolved id always has one or is the
/// full identifier the caller typed.
fn merged_plugin_enabled(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    plugin_id: &str,
) -> bool {
    if !plugin_id.contains('@') {
        return false;
    }
    let mut enabled = false;
    for scope in [
        crate::plugins::PluginScope::User,
        crate::plugins::PluginScope::Project,
        crate::plugins::PluginScope::Local,
    ] {
        match plugin_enabled_map(config_home, cwd, scope).get(plugin_id) {
            Some(serde_json::Value::Bool(value)) => enabled = *value,
            _ => {}
        }
    }
    enabled
}

/// Ids whose merged settings value is exactly `true`.
///
/// This is the `enabled` half of `loadAllPlugins` (`pluginLoader.ts:1898-1912`,
/// `:2057`: only `enabledValue === true` loads), read through the merge order
/// `getInitialSettings` documents (`settings.ts:801`: user → project → local →
/// policy, later wins). Array values are *not* enabled here
/// (`loadAllPlugins` compares `=== true`); they only count as "enabled" for
/// install-time closure skipping (`getEnabledPluginIdsForScope`).
fn enabled_plugin_ids_across_scopes(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
) -> std::collections::BTreeSet<String> {
    use crate::plugins::PluginScope;
    let mut values = serde_json::Map::new();
    for scope in [PluginScope::User, PluginScope::Project, PluginScope::Local] {
        for (id, value) in plugin_enabled_map(config_home, cwd, scope) {
            values.insert(id, value);
        }
    }
    for (id, value) in managed_plugin_enabled_map(config_home, cwd) {
        values.insert(id, value);
    }
    values
        .into_iter()
        .filter(|(_, value)| value.as_bool() == Some(true))
        .map(|(id, _)| id)
        .collect()
}

/// The enabled plugins `findReverseDependents` needs: id plus descriptor,
/// loaded from the recorded install path.
///
/// Legacy gets this from `loadAllPlugins()`; a plugin whose content is missing
/// is a load error there and is absent from the loaded list, so skipping it
/// here is the same outcome. Settings-first project/local ids with no
/// installation record are likewise invisible — they are not installed, and
/// these verbs do not read a marketplace cache to invent a manifest.
fn enabled_plugin_descriptors(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
) -> Vec<(String, crate::plugins::PluginDescriptor)> {
    enabled_plugin_ids_across_scopes(config_home, cwd)
        .into_iter()
        .filter_map(|id| {
            let directory = crate::plugins::installed_content_dir(config_home, &id)?;
            let descriptor = crate::plugins::load(&directory).ok()?;
            Some((id, descriptor))
        })
        .collect()
}

/// Remove an id (and, for a bare name, its `name@marketplace` siblings) from
/// one scope's settings document.
fn remove_plugin_enabled_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    scope: crate::plugins::PluginScope,
    plugin: &str,
    resolved_id: &str,
) -> Result<()> {
    let has_marketplace = plugin.contains('@');
    let prefix = format!("{plugin}@");
    if scope == crate::plugins::PluginScope::User {
        return update_enabled_plugins_in(config_home, |enabled| {
            enabled.remove(resolved_id);
            if !has_marketplace {
                enabled.retain(|key, _| !key.starts_with(&prefix));
            }
        });
    }
    let source = plugin_setting_source(scope)
        .context("managed scope cannot be written by a plugin command")?;
    let enabled = plugin_enabled_map(config_home, cwd, scope);
    let mut removal = serde_json::Map::new();
    for key in enabled.keys() {
        if key == resolved_id || (!has_marketplace && key.starts_with(&prefix)) {
            removal.insert(key.clone(), serde_json::Value::Null);
        }
    }
    if removal.is_empty() {
        return Ok(());
    }
    let paths = plugin_settings_paths(config_home, cwd);
    crate::config::update_settings_for_source(
        &paths,
        source,
        &serde_json::json!({ "enabledPlugins": removal }),
    )
}

/// Install one plugin (and, recursively, its dependencies) into the legacy
/// versioned cache and record it in `installed_plugins.json`.
///
/// `config_home` is the CLI's config root (`~/.codeness`), *not* the plugins
/// directory: every path decision here goes through `crate::plugins`, which is
/// the only place that knows the cache layout
/// (`{pluginsDir}/cache/{marketplace}/{plugin}/{version}`,
/// `pluginLoader.ts:139-166`) and the state file that points at it. Writing
/// content without the record would hand the orphan sweep an orphan it is
/// allowed to delete (`cacheUtils.ts:133-147` reads `installPath`).
fn install_local_plugin(
    config_home: &std::path::Path,
    plugin_name: &str,
    marketplace_name: &str,
    scope: crate::plugins::PluginScope,
    project_path: Option<&std::path::Path>,
    marketplaces: &std::collections::BTreeMap<String, crate::plugins::KnownMarketplace>,
    visiting: &mut std::collections::BTreeSet<String>,
    enabled: &mut Vec<String>,
    created: &mut Vec<std::path::PathBuf>,
) -> Result<()> {
    // Zip-cache mode: `cacheAndRegisterPlugin` converts every install into a
    // `.zip` when `isPluginZipCacheEnabled()` (`pluginInstallationHelpers.ts:204-209`)
    // regardless of the source kind, and it is the one cache writer every
    // install path reaches (`pluginInstallationHelpers.ts:458-473`). This CLI
    // cannot reproduce or reload that mode, and `plugins.rs::install_plugin`
    // already refuses it; the CLI's own install path sits on the same decision,
    // or `CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE=1 codeness plugin install a@b` would
    // record a directory-shaped install that a legacy tree holds as a `.zip`.
    crate::plugins::ensure_zip_cache_mode_supported(&crate::plugins::PluginDirEnv::from_env())?;
    let id = format!("{plugin_name}@{marketplace_name}");
    if !visiting.insert(id.clone()) {
        bail!("plugin dependency cycle detected at {id}");
    }
    let result = (|| -> Result<()> {
        let marketplace = marketplaces
            .get(marketplace_name)
            .with_context(|| format!("Marketplace '{marketplace_name}' not found"))?;
        // One reader for the cached document, shared with `available_plugins`
        // and `plugins.rs::install_plugin`: the nested
        // `.claude-plugin/marketplace.json` / plain-file probe is
        // `readCachedMarketplace` (`marketplaceManager.ts:2058-2074`) and lives
        // there once, so the CLI can never install from a document the session
        // could not load back.
        let manifest = crate::plugins::load_marketplace_manifest(&marketplace.install_location)?;
        let plugin = manifest
            .plugins
            .iter()
            .find(|plugin| plugin.name == plugin_name)
            .with_context(|| {
                format!("plugin '{plugin_name}' not found in marketplace '{marketplace_name}'")
            })?;
        // Dependencies ride on the entry — `PluginMarketplaceEntrySchema` is
        // `PluginManifestSchema().partial()` (`schemas.ts:1254-1284`) — and are
        // normalized by the same `parse_dependencies` the plugin manifest uses
        // (`DependencyRefSchema`, `schemas.ts:1367-1390`), so `dep@tools@^1`
        // resolves here exactly as it does at load time.
        for dependency in &plugin.dependencies {
            let (name, marketplace) = dependency
                .name
                .split_once('@')
                .map(|(name, marketplace)| (name, marketplace))
                .unwrap_or((dependency.name.as_str(), marketplace_name));
            validate_marketplace_name(name)?;
            validate_marketplace_name(marketplace)?;
            install_local_plugin(
                config_home,
                name,
                marketplace,
                scope,
                project_path,
                marketplaces,
                visiting,
                enabled,
                created,
            )?;
        }
        // An id that already resolves to content on disk keeps its version
        // directory; re-downloading over it would orphan the tree the state
        // file points at. The *scope* record is still written: installing the
        // same id at a second scope is how legacy's V2 file ends up with one
        // entry per scope (`installedPluginsManager.ts:537-573`).
        if let Some(existing) = crate::plugins::installed_content_dir(config_home, &id) {
            let version = crate::plugins::load_installed_plugins(config_home)
                .ok()
                .and_then(|state| {
                    state
                        .plugins
                        .get(&id)
                        .and_then(|entries| entries.first())
                        .and_then(|entry| entry.version.clone())
                })
                .unwrap_or_else(|| crate::plugins::UNKNOWN_PLUGIN_VERSION.to_owned());
            crate::plugins::record_scoped_installation_with_sha(
                config_home,
                &id,
                scope,
                project_path,
                &existing,
                &version,
                None,
            )?;
            enabled.push(id.clone());
            return Ok(());
        }
        // Stage outside the versioned path, then rename once the version is
        // known — `cachePlugin` + `cacheAndRegisterPlugin` do exactly this
        // (`pluginLoader.ts:911-977`, `pluginInstallationHelpers.ts:142-202`),
        // because `calculatePluginVersion` needs the materialized manifest.
        // The clone/package temp dirs go under the cache root too, so the final
        // rename is same-filesystem.
        let staged = crate::plugins::stage_plugin_content_dir(config_home, &id)?;
        let install = (|| -> Result<std::path::PathBuf> {
            let fetched = materialize_plugin_source(config_home, &manifest, plugin)?;
            let copied = copy_plugin_tree(&fetched.path, &staged);
            if let Some(path) = &fetched.cleanup {
                let _ = std::fs::remove_dir_all(path);
            }
            copied?;
            // A fetched clone carries `.git`; legacy removes it from the cached
            // tree (`pluginInstallationHelpers.ts:328-331`).
            crate::plugins::strip_git_directory(&staged)?;
            let descriptor = crate::plugins::load(&staged).map_err(|_| {
                anyhow::anyhow!("installed plugin is missing a valid .claude-plugin/plugin.json")
            })?;
            // Version precedence is `calculatePluginVersion`
            // (`pluginVersioning.ts:36-106`): manifest, then entry, then the
            // fetched git SHA shortened to 12 characters, then `unknown`.
            let version = descriptor
                .version
                .or_else(|| plugin.version.clone())
                .or_else(|| {
                    fetched
                        .git_commit_sha
                        .as_deref()
                        .map(|sha| sha.chars().take(12).collect::<String>())
                })
                .unwrap_or_else(|| crate::plugins::UNKNOWN_PLUGIN_VERSION.to_owned());
            let destination = crate::plugins::move_staged_plugin_to_versioned_cache(
                config_home,
                &id,
                &version,
                &staged,
            )?;
            crate::plugins::record_scoped_installation_with_sha(
                config_home,
                &id,
                scope,
                project_path,
                &destination,
                &version,
                fetched.git_commit_sha.as_deref(),
            )?;
            Ok(destination)
        })();
        let destination = match install {
            Ok(destination) => destination,
            Err(error) => {
                // The staging tree is a dot-prefixed sibling of real version
                // directories; leaving it behind would look like a half-installed
                // plugin to every later probe.
                let _ = std::fs::remove_dir_all(&staged);
                return Err(error);
            }
        };
        created.push(destination);
        enabled.push(id.clone());
        Ok(())
    })();
    visiting.remove(&id);
    result
}

/// Resolve or fetch one marketplace entry's plugin tree for install.
///
/// Thin wrapper over [`crate::plugins::materialize_plugin_source`], which is
/// the single implementation both install entry points now share. Before this
/// wrapper existed the local arm and the remote arm disagreed: local string
/// sources were canonicalized with a containment check, while the `github`/
/// `git`/`url` arm cloned and accepted the result uncritically. Keeping one
/// resolver is what makes "the tree an install copies" and "the tree
/// `plugins::install_plugin` copies" the same tree.
///
/// The returned cleanup directory — the clone or package-manager prefix — is
/// the caller's to remove once the tree has been copied.
fn materialize_plugin_source(
    config_home: &std::path::Path,
    manifest: &crate::plugins::MarketplaceManifest,
    plugin: &crate::plugins::MarketplacePlugin,
) -> Result<crate::plugins::FetchedPluginSource> {
    crate::plugins::materialize_plugin_source(config_home, manifest, plugin)
}

/// Parse `--scope/-s`, `--cowork` and `--keep-data` out of the uninstall tail.
fn plugin_uninstall_options(args: &[String]) -> Result<(String, bool, bool)> {
    let mut scope = "user".to_owned();
    let mut cowork = false;
    let mut keep_data = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--cowork" => cowork = true,
            "--keep-data" => keep_data = true,
            "--scope" | "-s" => {
                index += 1;
                scope = args
                    .get(index)
                    .map(String::clone)
                    .context("--scope requires a value")?;
            }
            value if value.starts_with("--scope=") => {
                scope = value["--scope=".len()..].to_owned();
            }
            value if value.starts_with("-s=") => {
                scope = value["-s=".len()..].to_owned();
            }
            value => bail!("unknown plugin uninstall option: {value}"),
        }
        index += 1;
    }
    Ok((scope, cowork, keep_data))
}

fn plugin_uninstall_command(args: &[String]) -> Result<()> {
    match plugin_uninstall_text(args) {
        Ok(message) => {
            // Legacy's wrapper tick (`pluginCliCommands.ts:166`).
            println!("✔ {message}");
            Ok(())
        }
        Err(error) => {
            plugin_action_error("uninstall", plugin_identifier_from(args).as_deref(), error)
        }
    }
}

/// Uninstall or unregister an installed plugin and return the confirmation
/// line. Shared by `codeness plugin uninstall` and the interactive `/plugin`.
///
/// Content is addressed through `crate::plugins`, i.e. the versioned cache
/// path recorded in `installed_plugins.json` (`pluginLoader.ts:2051-2059`) —
/// never a directory name guessed from the id, which is what made the old flat
/// layout unreadable to the orphan sweep. A full uninstall removes the record,
/// stamps the version `.orphaned_at` and deletes the persistent
/// `${CLAUDE_PLUGIN_DATA}` directory through
/// `crate::plugins::uninstall_plugin_scope_in` — `removePluginInstallation` +
/// `markPluginVersionOrphaned` + `deletePluginDataDir`
/// (`pluginOperations.ts:519-541`); it does **not** delete the content, which
/// the 7-day sweep reaps (`cacheUtils.ts:74-116`). `--keep-data` keeps the
/// data directory only — the record and the orphan mark still run, exactly the
/// `!keepData` argument of `uninstallPluginOp` (`pluginCliCommands.ts:158-160`).
pub fn plugin_uninstall_text(args: &[String]) -> Result<String> {
    plugin_uninstall_text_in(&plugin_config_home()?, args)
}

/// Same, with the config home supplied (see [`plugin_toggle_text_in`]).
pub fn plugin_uninstall_text_in(config_home: &std::path::Path, args: &[String]) -> Result<String> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    plugin_uninstall_text_at(config_home, &cwd, args)
}

/// [`plugin_uninstall_text_in`] with the working directory supplied, because a
/// `project`/`local` uninstall removes the record keyed by that directory and
/// deletes the matching settings key (`pluginOperations.ts:455-505`).
pub fn plugin_uninstall_text_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[String],
) -> Result<String> {
    let args = plugin_positional_first(args, &["--scope", "-s"]);
    let identifier = args
        .first()
        .context("usage: codeness plugin uninstall <PLUGIN[@MARKETPLACE]>")?;
    let (scope_value, cowork, keep_data) = plugin_uninstall_options(&args)?;
    // `--cowork` is checked before scope validity for uninstall
    // (`plugins.ts:708-721`).
    if cowork && scope_value != "user" {
        return Err(plugin_usage_error(
            "--cowork can only be used with user scope",
        ));
    }
    let scope = installable_scope(&scope_value)?;
    let (plugin, marketplace) = identifier
        .split_once('@')
        .map(|(plugin, marketplace)| (plugin, Some(marketplace)))
        .unwrap_or((identifier.as_str(), None));
    validate_marketplace_name(plugin)?;
    if let Some(marketplace) = marketplace {
        validate_marketplace_name(marketplace)?;
    }
    // The id resolver below keeps this CLI's long-standing "was not found"
    // message (`resolve_installed_identifier`); legacy's uninstall op answers
    // the same state with `Plugin "…" not found in installed plugins`.
    let id = match resolve_installed_identifier(config_home, plugin, marketplace) {
        Ok(id) => id,
        Err(error) if error.to_string().contains("was not found") => {
            bail!("Plugin \"{identifier}\" not found in installed plugins")
        }
        Err(error) => return Err(error),
    };
    let project_path = project_path_for_scope(scope, cwd);
    let installed = crate::plugins::load_installed_plugins(config_home)?;
    if installed
        .installation_at(&id, scope, project_path.as_deref())
        .is_none()
    {
        // `uninstallPluginOp`'s three scope-mismatch branches
        // (`pluginOperations.ts:481-499`), in its order. Which scope is named
        // comes from `getPluginInstallationFromV2` (`:258-298`), not from the
        // first record in the list — a `[user, project]` id must answer
        // `project` here or the `.codeness/settings.json` branch never runs.
        if let Some(actual) = installed.reported_scope(&id, cwd)
            && actual != scope
        {
            if actual == crate::plugins::PluginScope::Project {
                bail!(
                    "Plugin \"{identifier}\" is enabled at project scope (.codeness/settings.json, shared with your team). To disable just for you: claude plugin disable {identifier} --scope local"
                );
            }
            bail!(
                "Plugin \"{identifier}\" is installed in {} scope, not {}. Use --scope {} to uninstall.",
                actual.as_str(),
                scope.as_str(),
                actual.as_str()
            );
        }
        bail!(
            "Plugin \"{identifier}\" is not installed in {} scope. Use --scope to specify the correct scope.",
            scope.as_str()
        );
    }
    // `uninstallPluginOp` captures the reverse dependents from the
    // pre-uninstall snapshot (`loadAllPlugins` runs before any write,
    // `pluginOperations.ts:431-432`, `:546-551`) and warns without blocking:
    // a graph whose target is delisted must still be tearable down. The scan
    // runs before `remove_plugin_enabled_at` for the same reason — the target
    // itself is excluded, but every other plugin's enabled state must still be
    // the state the user had when they asked.
    let reverse_dependents = {
        let plugins = enabled_plugin_descriptors(config_home, cwd);
        crate::plugins::find_reverse_dependents(&plugins, &id)
    };
    remove_plugin_enabled_at(config_home, cwd, scope, identifier, &id)?;
    // Everything after the settings key lives in `plugins.rs`
    // (`pluginOperations.ts:505-541`): drop this scope's installation record,
    // and — only when no scope remains — stamp every version no installation
    // points at with `.orphaned_at`, delete the data directory (unless
    // `--keep-data`) and wipe stored options.
    let outcome = crate::plugins::uninstall_plugin_entry_in(
        config_home,
        &id,
        scope,
        project_path.as_deref(),
        !keep_data,
        &crate::plugins::PluginDirEnv::from_env(),
    )?;
    for note in &outcome.notes {
        // Legacy logs these and still reports success (`cacheUtils.ts:59-63`).
        eprintln!("Warning: {note}");
    }
    let suffix = format!(
        " (scope: {}){}",
        scope.as_str(),
        crate::plugins::reverse_dependents_suffix(&reverse_dependents)
    );
    // Legacy's body is the bare `pluginName` plus an unconditional scope
    // suffix (`pluginOperations.ts:551`), and `--keep-data` does not change it:
    // the flag only skips the data-directory delete on the way in
    // (`pluginCliCommands.ts:158-166` passes `!keepData`), so both spellings
    // print the same confirmation. The warning tail is appended after the
    // scope suffix, exactly as `formatReverseDependentsSuffix` composes it.
    let plugin_name = id.split_once('@').map_or(id.as_str(), |(name, _)| name);
    Ok(format!(
        "Successfully uninstalled plugin: {plugin_name}{suffix}"
    ))
}

/// `plugin update <plugin> [--scope <scope>] [--cowork]`.
///
/// Legacy's wrapper (`pluginCliCommands.ts:293-343`) prints the "Checking for
/// updates…" preamble, runs `updatePluginOp`, prints the result line, and
/// turns any failure into `✘ Failed to update plugin "<id>": <message>` on
/// stderr with rc 1 (`handlePluginCommandError`, `:63-87`). The port reproduces
/// that wrapper here rather than letting the generic `codeness:` renderer
/// decorate the message, because the wrapper text is what legacy's CLI
/// promises. Scope validation errors are **not** wrapped — `pluginUpdateHandler`
/// calls `cliError` directly (`plugins.ts:860-875`).
fn plugin_update_command(args: &[String]) -> Result<()> {
    let args = plugin_positional_first(args, &["--scope", "-s"]);
    let identifier = args
        .first()
        .context("usage: codeness plugin update <PLUGIN[@MARKETPLACE]>")?
        .clone();
    let (scope_value, cowork) = match plugin_scope_options(&args, 1, "update") {
        Ok(value) => value,
        Err(error) => plugin_cli_error(&error.to_string()),
    };
    // `pluginUpdateHandler` validates the scope before comparing `--cowork`
    // (`plugins.ts:860-875`), unlike install/uninstall.
    let scope = match update_scope(&scope_value) {
        Ok(scope) => scope,
        Err(error) => plugin_cli_error(&error.to_string()),
    };
    if cowork && scope != crate::plugins::PluginScope::User {
        plugin_cli_error("--cowork can only be used with user scope");
    }
    let config_home = plugin_config_home()?;
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    println!(
        "Checking for updates for plugin \"{identifier}\" at {} scope…",
        scope.as_str()
    );
    match plugin_update_text_at(&config_home, &cwd, &identifier, scope) {
        Ok(message) => {
            // Legacy's wrapper ticks the result line (`pluginCliCommands.ts:315`).
            println!("✔ {message}");
            Ok(())
        }
        Err(error) => plugin_cli_error(&format!(
            "✘ Failed to update plugin \"{identifier}\": {error}"
        )),
    }
}

/// Legacy `cliError`: raw sentence on stderr, rc 1, nothing else
/// (`src/cli/exit.ts:17-23`).
fn plugin_cli_error(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

/// Update a plugin and return the operation's result line. Shared by the CLI
/// wrapper above and the interactive `/plugin` surface.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_update_text(args: &[String]) -> Result<String> {
    plugin_update_text_in(&plugin_config_home()?, args)
}

/// Same, with the config home supplied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_update_text_in(config_home: &std::path::Path, args: &[String]) -> Result<String> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    let args = plugin_positional_first(args, &["--scope", "-s"]);
    let identifier = args
        .first()
        .context("usage: codeness plugin update <PLUGIN[@MARKETPLACE]>")?;
    let (scope_value, cowork) = plugin_scope_options(&args, 1, "update")?;
    let scope = update_scope(&scope_value)?;
    if cowork && scope != crate::plugins::PluginScope::User {
        return Err(plugin_usage_error(
            "--cowork can only be used with user scope",
        ));
    }
    plugin_update_text_at(config_home, &cwd, identifier, scope)
}

/// [`plugin_update_text_in`] with the working directory supplied and the
/// scope already validated.
///
/// Mirrors `updatePluginOp` + `performPluginUpdate`
/// (`pluginOperations.ts:851-1070`): resolve the marketplace entry, require a
/// record for this scope/project pair, calculate the source version, answer
/// "already at the latest" when it matches, otherwise copy into the versioned
/// cache, repoint the record (`updateInstallationPathOnDisk`) and mark the
/// superseded version orphaned when nothing else references it.
pub fn plugin_update_text_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    identifier: &str,
    scope: crate::plugins::PluginScope,
) -> Result<String> {
    let (plugin_name, marketplace_name) = match identifier.split_once('@') {
        Some((plugin, marketplace)) if !plugin.is_empty() && !marketplace.is_empty() => {
            (plugin.to_owned(), marketplace.to_owned())
        }
        _ => resolve_unqualified_plugin_in(config_home, identifier)
            .map_err(|_| anyhow::anyhow!("Plugin \"{identifier}\" not found"))?,
    };
    let marketplaces = crate::plugins::read_known_marketplaces(config_home)?;
    // `getPluginById` returns null for both "marketplace missing" and "plugin
    // missing", and `updatePluginOp` renders that one sentence
    // (`pluginOperations.ts:858-867`).
    let Some(marketplace) = marketplaces.get(&marketplace_name) else {
        bail!("Plugin \"{plugin_name}\" not found");
    };
    let manifest = crate::plugins::load_marketplace_manifest(&marketplace.install_location)?;
    let Some(plugin) = manifest
        .plugins
        .iter()
        .find(|plugin| plugin.name == plugin_name)
    else {
        bail!("Plugin \"{plugin_name}\" not found");
    };
    let id = format!("{plugin_name}@{marketplace_name}");
    let installed = crate::plugins::load_installed_plugins(config_home)?;
    if !installed.is_installed(&id) {
        bail!("Plugin \"{plugin_name}\" is not installed");
    }
    let project_path = project_path_for_scope(scope, cwd);
    let Some(installation) = installed
        .installation_at(&id, scope, project_path.as_deref())
        .cloned()
    else {
        let scope_desc = match &project_path {
            Some(path) => format!("{} ({})", scope.as_str(), path.display()),
            None => scope.as_str().to_owned(),
        };
        bail!("Plugin \"{plugin_name}\" is not installed at scope {scope_desc}");
    };
    let fetched = crate::plugins::materialize_plugin_source(config_home, &manifest, plugin)?;
    let result = (|| -> Result<String> {
        // `calculatePluginVersion` (`pluginVersioning.ts:36-106`): manifest
        // version, then marketplace entry version, then the fetched git SHA
        // shortened to 12, then `unknown`.
        let version = crate::plugins::load(&fetched.path)
            .ok()
            .and_then(|descriptor| descriptor.version)
            .or_else(|| plugin.version.clone())
            .or_else(|| {
                fetched
                    .git_commit_sha
                    .as_deref()
                    .map(|sha| sha.chars().take(12).collect::<String>())
            })
            .unwrap_or_else(|| crate::plugins::UNKNOWN_PLUGIN_VERSION.to_owned());
        let versioned = crate::plugins::plugin_install_dir(config_home, &id, &version)?;
        if installation.version.as_deref() == Some(version.as_str())
            || installation.install_path == versioned
        {
            return Ok(format!(
                "{plugin_name} is already at the latest version ({version})."
            ));
        }
        let staged =
            crate::plugins::stage_plugin_content_dir(config_home, &format!("update-{id}"))?;
        let moved = (|| -> Result<std::path::PathBuf> {
            copy_plugin_tree(&fetched.path, &staged)?;
            crate::plugins::strip_git_directory(&staged)?;
            crate::plugins::move_staged_plugin_to_versioned_cache(
                config_home,
                &id,
                &version,
                &staged,
            )
        })();
        let destination = match moved {
            Ok(destination) => destination,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(error);
            }
        };
        crate::plugins::update_installation_path(
            config_home,
            &id,
            scope,
            project_path.as_deref(),
            &destination,
            &version,
            fetched.git_commit_sha.as_deref(),
        )?;
        // `performPluginUpdate` marks the old version only when no installation
        // still points at it (`pluginOperations.ts:1030-1045`).
        if installation.install_path != destination {
            let state = crate::plugins::load_installed_plugins(config_home)?;
            let still_referenced = state
                .plugins
                .values()
                .flatten()
                .any(|entry| entry.install_path == installation.install_path);
            if !still_referenced {
                let _ =
                    crate::plugins::mark_plugin_version_orphaned_now(&installation.install_path);
            }
        }
        let scope_desc = match &project_path {
            Some(path) => format!("{} ({})", scope.as_str(), path.display()),
            None => scope.as_str().to_owned(),
        };
        Ok(format!(
            "Plugin \"{plugin_name}\" updated from {} to {version} for scope {scope_desc}. Restart to apply changes.",
            installation.version.as_deref().unwrap_or("unknown")
        ))
    })();
    if let Some(cleanup) = &fetched.cleanup {
        let _ = std::fs::remove_dir_all(cleanup);
    }
    result
}

/// `{config_root}` (the CLI config home) that every plugin path derives from.
///
/// `marketplace_config_path` is `{config_home}/plugins/known_marketplaces.json`,
/// so the home is two levels up.
fn plugin_config_home() -> Result<std::path::PathBuf> {
    Ok(marketplace_config_path()?
        .parent()
        .and_then(std::path::Path::parent)
        .context("plugin config has no config root")?
        .to_path_buf())
}

/// Turn the user's `PLUGIN` or `PLUGIN@MARKETPLACE` into a real installed id.
///
/// `installed_plugins.json` is the only authority — legacy answers "is this
/// installed" from it and nothing else (`pluginOperations.ts:480-501`,
/// `cacheUtils.ts:133-147`), so a bare name is matched against *recorded* ids
/// that still have content on disk. A cache directory with no record is not an
/// installation; see [`crate::plugins::installed_content_dir`] for why probing
/// the tree would be a invention.
fn resolve_installed_identifier(
    config_home: &std::path::Path,
    plugin: &str,
    marketplace: Option<&str>,
) -> Result<String> {
    if let Some(marketplace) = marketplace {
        let id = format!("{plugin}@{marketplace}");
        if crate::plugins::installed_content_dir(config_home, &id).is_some() {
            return Ok(id);
        }
        bail!("installed plugin '{id}' was not found");
    }
    let mut matches: Vec<String> = crate::plugins::installed_plugin_ids(config_home)
        .into_iter()
        .filter(|id| crate::plugins::installed_content_dir(config_home, id).is_some())
        .filter(|id| id.split_once('@').is_some_and(|(name, _)| name == plugin))
        .collect();
    matches.sort();
    matches.dedup();
    match matches.as_slice() {
        [] => bail!("installed plugin '{plugin}' was not found"),
        [only] => Ok(only.clone()),
        _ => {
            bail!("plugin '{plugin}' has multiple marketplace installs; use PLUGIN@MARKETPLACE")
        }
    }
}

fn plugin_toggle_command(args: &[String], action: &str) -> Result<()> {
    let all = args
        .iter()
        .any(|argument| argument == "--all" || argument == "-a");
    match plugin_toggle_text(args, action) {
        Ok(message) => {
            // Legacy's wrapper tick (`pluginCliCommands.ts:207`, `:248`).
            println!("✔ {message}");
            Ok(())
        }
        Err(error) if all => plugin_action_error("disable all", None, error),
        Err(error) => plugin_action_error(action, plugin_identifier_from(args).as_deref(), error),
    }
}

/// Enable, disable, or disable-all installed plugins and return the
/// confirmation line. Shared by the CLI and the interactive `/plugin`.
pub fn plugin_toggle_text(args: &[String], action: &str) -> Result<String> {
    plugin_toggle_text_in(&plugin_config_home()?, args, action)
}

/// Same, with the config home supplied.
///
/// `commands.rs` has an established `_in` convention for exactly this —
/// `uninstall_plugin_scope_in` in `plugins.rs` exists so the data-dir side of an
/// uninstall is testable without mutating the process environment. Every
/// plugin and marketplace entry point takes the home as a parameter now
/// (`plugin_install_text_in`, `plugin_uninstall_text_in`,
/// `add_marketplace_text_in`, `remove_marketplace_text_in`), because edition
/// 2024 makes `set_var` unsafe in a multithreaded test binary: a black-box test
/// of "install lands in `cache/{m}/{p}/{v}`" could otherwise only be written
/// by racing `CODENESS_CONFIG_DIR` from the environment.
pub fn plugin_toggle_text_in(
    config_home: &std::path::Path,
    args: &[String],
    action: &str,
) -> Result<String> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    plugin_toggle_text_at(config_home, &cwd, args, action)
}

/// [`plugin_toggle_text_in`] with the working directory supplied, because
/// `--scope project|local` writes that directory's settings file and an
/// omitted scope auto-detects over local → project → user
/// (`findPluginInSettings`, `pluginOperations.ts:180-201`).
pub fn plugin_toggle_text_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[String],
    action: &str,
) -> Result<String> {
    let args = plugin_positional_first(args, &["--scope", "-s"]);
    let all = args
        .iter()
        .any(|argument| argument == "--all" || argument == "-a");
    if all {
        // `pluginDisableHandler` (`plugins.ts:786-799`): a specific plugin and
        // `--scope` are both refused next to `--all`.
        if args.iter().any(|argument| !argument.starts_with('-')) {
            bail!("Cannot use --all with a specific plugin");
        }
        if action != "disable" {
            bail!("usage: codeness plugin disable --all");
        }
        if args.iter().any(|argument| {
            argument == "--scope"
                || argument == "-s"
                || argument.starts_with("--scope=")
                || argument.starts_with("-s=")
        }) {
            bail!("Cannot use --scope with --all");
        }
        return set_all_plugins_enabled_at(config_home, cwd, false);
    }
    if action == "disable" && args.is_empty() {
        bail!("Please specify a plugin name or use --all to disable all plugins");
    }
    let identifier = args
        .first()
        .context("usage: codeness plugin enable|disable <PLUGIN[@MARKETPLACE]>")?;
    let (scope_value, cowork, explicit_scope) = plugin_toggle_options(&args)?;
    // `pluginEnableHandler`/`pluginDisableHandler` validate the scope first and
    // compare `--cowork` against it second (`plugins.ts:744-760`, `:810-829`),
    // with their own message: quoted value, `Valid scopes:` and no `managed`.
    let explicit = explicit_scope
        .then(|| toggle_scope(&scope_value))
        .transpose()?;
    if cowork && explicit.is_some_and(|scope| scope != crate::plugins::PluginScope::User) {
        return Err(plugin_usage_error(
            "--cowork can only be used with user scope",
        ));
    }
    // `--cowork` with no `--scope` is user scope, not auto-detection
    // (`plugins.ts:761-764` / `:836-839`: `if (options.cowork && scope ===
    // undefined) scope = 'user'`). Auto-detecting here would write the project
    // settings file under a flag that means "user only".
    let cowork_forces_user = cowork && explicit.is_none();
    let (plugin, marketplace) = identifier
        .split_once('@')
        .map(|(plugin, marketplace)| (plugin, Some(marketplace)))
        .unwrap_or((identifier.as_str(), None));
    validate_marketplace_name(plugin)?;
    if let Some(marketplace) = marketplace {
        validate_marketplace_name(marketplace)?;
    }
    let found = find_plugin_in_settings(config_home, cwd, identifier);
    let (resolved, scope) = match (explicit, found.clone()) {
        (Some(scope), Some((id, _))) => (id, scope),
        (Some(scope), None) => {
            if identifier.contains('@') {
                (identifier.to_owned(), scope)
            } else {
                bail!(
                    "Plugin \"{identifier}\" not found in settings. Use plugin@marketplace format."
                );
            }
        }
        (None, Some((id, found_scope))) => (
            id,
            if cowork_forces_user {
                crate::plugins::PluginScope::User
            } else {
                found_scope
            },
        ),
        (None, None) => {
            if identifier.contains('@') {
                // A full id that is not in any settings scope defaults to user,
                // matching install's default (`pluginOperations.ts:637-642`).
                (identifier.to_owned(), crate::plugins::PluginScope::User)
            } else {
                bail!(
                    "Plugin \"{identifier}\" not found in any editable settings scope. Use plugin@marketplace format."
                );
            }
        }
    };
    // Cross-scope hint (`pluginOperations.ts:664-688`): a lower-precedence
    // explicit scope is refused when the plugin already lives in a higher one;
    // writing a higher-precedence scope is the documented override.
    let scope_rank = |scope: crate::plugins::PluginScope| match scope {
        crate::plugins::PluginScope::User | crate::plugins::PluginScope::Managed => 0,
        crate::plugins::PluginScope::Project => 1,
        crate::plugins::PluginScope::Local => 2,
    };
    let found_scope = found.as_ref().map(|(_, scope)| *scope);
    if let Some(explicit) = explicit
        && let Some(found_scope) = found_scope
        && found_scope != explicit
        && scope_rank(explicit) <= scope_rank(found_scope)
        && !plugin_enabled_map(config_home, cwd, explicit).contains_key(&resolved)
    {
        bail!(
            "Plugin \"{identifier}\" is installed at {} scope, not {}. Use --scope {} or omit --scope to auto-detect.",
            found_scope.as_str(),
            explicit.as_str(),
            found_scope.as_str()
        );
    }
    // Idempotency (`pluginOperations.ts:690-707`): with an explicit scope the
    // current state is that scope's own `enabledPlugins[id] === true`, and a
    // write that would not change it is reported as a failure, not as another
    // success. A more specific scope than the one already mentioning the
    // plugin is an *override* write: its own map is usually empty, so it is
    // compared against the merged state it means to mask. Auto-detection also
    // reads the merged state (`pluginOperations.ts:690-706`), including an id
    // absent everywhere (disabled, not an opportunity to write false again).
    let is_override = match (explicit, found_scope) {
        (Some(explicit), Some(found_scope)) => scope_rank(explicit) > scope_rank(found_scope),
        _ => false,
    };
    let currently_enabled = if let Some(explicit) = explicit.filter(|_| !is_override) {
        plugin_enabled_map(config_home, cwd, explicit).get(&resolved)
            == Some(&serde_json::Value::Bool(true))
    } else {
        merged_plugin_enabled(config_home, cwd, &resolved)
    };
    let desired = action == "enable";
    if desired == currently_enabled {
        let suffix = explicit.map_or(String::new(), |scope| {
            format!(" at {} scope", scope.as_str())
        });
        bail!(
            "Plugin \"{identifier}\" is already {}{suffix}",
            if desired { "enabled" } else { "disabled" },
        );
    }
    // `setPluginEnabledOp` captures reverse dependents only when disabling,
    // from the pre-write snapshot (`pluginOperations.ts:712-718`), and appends
    // the warning to the result (`:738-741`). Enable never warns.
    let reverse_dependents = if action == "disable" {
        let plugins = enabled_plugin_descriptors(config_home, cwd);
        crate::plugins::find_reverse_dependents(&plugins, &resolved)
    } else {
        Vec::new()
    };
    if action == "enable" {
        // Preserve activation's migration of an already-installed flat tree;
        // only an absent full ID stays purely declarative (SVC-006).
        let _ = crate::plugins::installed_content_dir(config_home, &resolved);
        // Legacy's full-id path is settings-first at every scope: activation
        // materializes it on a later load (pluginOperations.ts:637-642,721-727).
        write_plugin_enabled_at(
            config_home,
            cwd,
            scope,
            std::slice::from_ref(&resolved),
            true,
        )?;
        return Ok(toggle_message("enabled", &resolved, scope));
    }
    if scope == crate::plugins::PluginScope::User {
        // Legacy writes `[pluginId]: false` (`pluginOperations.ts:721-727`),
        // where `pluginId` is the *resolved* settings key/full id. Writing the
        // typed identifier instead left `demo@tools: true` in place when the
        // user disabled by bare name, so the plugin stayed enabled.
        let key = resolved.clone();
        update_enabled_plugins_in(config_home, move |enabled| {
            enabled.insert(key, serde_json::Value::Bool(false));
        })?;
    } else {
        write_plugin_enabled_at(
            config_home,
            cwd,
            scope,
            std::slice::from_ref(&resolved),
            false,
        )?;
    }
    Ok(format!(
        "{}{}",
        toggle_message("disabled", &resolved, scope),
        crate::plugins::reverse_dependents_suffix(&reverse_dependents)
    ))
}

/// `Successfully {operation} plugin: {name} (scope: {scope})`.
///
/// Legacy takes the name from `parsePluginIdentifier(pluginId).name` and
/// appends the resolved scope unconditionally (`pluginOperations.ts:741`), so
/// the user scope keeps its suffix and a `demo@tools` id prints `demo`.
fn toggle_message(
    operation: &str,
    resolved_id: &str,
    scope: crate::plugins::PluginScope,
) -> String {
    let plugin_name = resolved_id
        .split_once('@')
        .map_or(resolved_id, |(name, _)| name);
    format!(
        "Successfully {operation} plugin: {plugin_name} (scope: {})",
        scope.as_str()
    )
}

/// Parse `--scope/-s` and `--cowork` out of an enable/disable tail.
fn plugin_toggle_options(args: &[String]) -> Result<(String, bool, bool)> {
    let mut scope = "user".to_owned();
    let mut cowork = false;
    let mut explicit_scope = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--cowork" => cowork = true,
            "--scope" | "-s" => {
                index += 1;
                scope = args
                    .get(index)
                    .map(String::clone)
                    .context("--scope requires a value")?;
                explicit_scope = true;
            }
            value if value.starts_with("--scope=") => {
                scope = value["--scope=".len()..].to_owned();
                explicit_scope = true;
            }
            value if value.starts_with("-s=") => {
                scope = value["-s=".len()..].to_owned();
                explicit_scope = true;
            }
            value => bail!(
                "usage: codeness plugin enable|disable <PLUGIN[@MARKETPLACE]> (unknown option {value})"
            ),
        }
        index += 1;
    }
    Ok((scope, cowork, explicit_scope))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn set_all_plugins_enabled(enabled: bool) -> Result<String> {
    set_all_plugins_enabled_in(&plugin_config_home()?, enabled)
}

/// Same, with the config home supplied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_all_plugins_enabled_in(config_home: &std::path::Path, enabled: bool) -> Result<String> {
    let cwd = std::env::current_dir().context("cannot locate the current directory")?;
    set_all_plugins_enabled_at(config_home, &cwd, enabled)
}

/// [`set_all_plugins_enabled_in`] with the working directory supplied.
///
/// Legacy's `disableAllPluginsOp` walks `getPluginEditableScopes()` — the
/// merged map of every settings source that can turn a plugin on, policy
/// included — and disables each id in the most specific scope that mentions it
/// (`pluginOperations.ts:770-812`). One settings write per id mirrors that loop
/// and is what makes a partial failure expressible.
pub fn set_all_plugins_enabled_at(
    config_home: &std::path::Path,
    cwd: &std::path::Path,
    enabled: bool,
) -> Result<String> {
    use crate::plugins::PluginScope;
    // `getPluginEditableScopes` (`pluginStartupCheck.ts:96-163`) applies its
    // sources in precedence order — managed → user → project → local — and
    // every source can both enable a plugin and explicitly disable one, with
    // the last mention deciding the winner *and* the owning scope. Managed is
    // part of the walk: legacy hands policy-enabled ids to
    // `setPluginEnabledOp` like any other, so they count towards the `--all`
    // total and can fail individually.
    //
    // `preserve_order` is on for `serde_json`, so `order` reproduces legacy's
    // Map insertion order (managed first, then the editable scopes).
    let mut order: Vec<String> = Vec::new();
    let mut state: std::collections::BTreeMap<String, (bool, PluginScope)> =
        std::collections::BTreeMap::new();
    for (scope, map) in [
        (
            PluginScope::Managed,
            managed_plugin_enabled_map(config_home, cwd),
        ),
        (
            PluginScope::User,
            plugin_enabled_map(config_home, cwd, PluginScope::User),
        ),
        (
            PluginScope::Project,
            plugin_enabled_map(config_home, cwd, PluginScope::Project),
        ),
        (
            PluginScope::Local,
            plugin_enabled_map(config_home, cwd, PluginScope::Local),
        ),
    ] {
        for (id, value) in map {
            if !state.contains_key(&id) {
                order.push(id.clone());
            }
            // `getPluginEditableScopes` reports enabled ids; a boolean false or
            // an empty array is not one.
            let is_enabled = match value {
                serde_json::Value::Bool(value) => value,
                serde_json::Value::Array(ref items) => !items.is_empty(),
                _ => false,
            };
            state.insert(id, (is_enabled, scope));
        }
    }
    // A managed-owned id is not writable in place, and legacy's scope
    // auto-detection never consults policy settings: a full id that no editable
    // scope mentions resolves to user (`pluginOperations.ts:637-647`), which is
    // where the explicit `false` lands.
    let mut per_scope: Vec<(PluginScope, Vec<String>)> = Vec::new();
    for id in order {
        let Some((true, owner)) = state.get(&id) else {
            continue;
        };
        let target = if *owner == PluginScope::Managed {
            PluginScope::User
        } else {
            *owner
        };
        // `position` rather than `last_mut()`: the borrow must end before the
        // push, and an id can be the only member of a scope it opened earlier.
        match per_scope.iter().position(|(scope, _)| *scope == target) {
            Some(index) => per_scope[index].1.push(id),
            None => per_scope.push((target, vec![id])),
        }
    }
    if per_scope.is_empty() {
        // `disableAllPluginsOp` (`pluginOperations.ts:784-788`).
        return Ok(if enabled {
            "No disabled plugins to enable".to_owned()
        } else {
            "No enabled plugins to disable".to_owned()
        });
    }
    // Legacy disables one id at a time and keeps going after a failed write
    // (`pluginOperations.ts:790-812`), so the result counts successes and
    // lists failures instead of aborting on the first error.
    let mut done = Vec::new();
    let mut errors = Vec::new();
    for (scope, ids) in per_scope {
        for id in ids {
            match write_plugin_enabled_at(
                config_home,
                cwd,
                scope,
                std::slice::from_ref(&id),
                enabled,
            ) {
                Ok(()) => done.push(id),
                // Legacy pushes the operation's own result message:
                // `${pluginId}: ${result.message}` where a failed
                // `setPluginEnabledOp` answers `Failed to <op> plugin: <err>`
                // (`pluginOperations.ts:728-733`, `:796-797`).
                Err(error) => errors.push(format!(
                    "{id}: Failed to {} plugin: {error}",
                    if enabled { "enable" } else { "disable" }
                )),
            }
        }
    }
    let verb = if enabled { "Enabled" } else { "Disabled" };
    if !errors.is_empty() {
        return Err(anyhow::anyhow!(
            "{verb} {}, {} failed:\n{}",
            plural_with_count(done.len(), "plugin"),
            errors.len(),
            errors.join("\n")
        ));
    }
    Ok(format!(
        "{verb} {}",
        plural_with_count(done.len(), "plugin")
    ))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn update_enabled_plugins(
    update: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<()> {
    update_enabled_plugins_in(&plugin_config_home()?, update)
}

/// Same, with the config home supplied.
pub fn update_enabled_plugins_in(
    config_home: &std::path::Path,
    update: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<()> {
    let config_path = config_home.join("config.json");
    crate::config::update_global_config(
        &config_path,
        &crate::config::default_global_config(),
        Some(&config_home.join("backups")),
        |value| {
            let object = value
                .as_object_mut()
                .context("plugin configuration must be a JSON object")?;
            let mut enabled = object
                .remove("enabledPlugins")
                .or_else(|| object.remove("enabled_plugins"))
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            update(&mut enabled);
            object.insert("enabledPlugins".into(), serde_json::Value::Object(enabled));
            Ok(())
        },
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn resolve_unqualified_plugin(plugin_name: &str) -> Result<(String, String)> {
    resolve_unqualified_plugin_in(&plugin_config_home()?, plugin_name)
}

/// Same, with the config home supplied (see [`plugin_toggle_text_in`]).
fn resolve_unqualified_plugin_in(
    config_home: &std::path::Path,
    plugin_name: &str,
) -> Result<(String, String)> {
    validate_marketplace_name(plugin_name)?;
    let config = read_marketplace_map(&crate::plugins::known_marketplaces_path(config_home))?;
    let mut matches = Vec::new();
    for (marketplace, entry) in config {
        let Some(location) = entry
            .get("installLocation")
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let root = std::path::PathBuf::from(location);
        let manifest = if root.is_file() {
            root
        } else {
            let nested = root.join(".claude-plugin").join("marketplace.json");
            if nested.is_file() {
                nested
            } else {
                root.join("marketplace.json")
            }
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(
            &std::fs::read_to_string(manifest).unwrap_or_default(),
        ) else {
            continue;
        };
        if value
            .get("plugins")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|plugins| {
                plugins.iter().any(|plugin| {
                    plugin.get("name").and_then(serde_json::Value::as_str) == Some(plugin_name)
                })
            })
        {
            matches.push(marketplace);
        }
    }
    match matches.as_slice() {
        [marketplace] => Ok((plugin_name.to_owned(), marketplace.clone())),
        [] => bail!("plugin '{plugin_name}' was not found in configured marketplaces"),
        _ => bail!(
            "plugin '{plugin_name}' exists in multiple marketplaces; use {plugin_name}@MARKETPLACE"
        ),
    }
}

fn copy_plugin_tree(source: &std::path::Path, destination: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            bail!(
                "plugin source contains unsupported symlink: {}",
                path.display()
            );
        } else if metadata.is_dir() {
            copy_plugin_tree(&path, &target)?;
        } else if metadata.is_file() {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn plugin_list_command(args: &[String]) -> Result<()> {
    for line in plugin_list_stdout(args)? {
        println!("{line}");
    }
    Ok(())
}

/// The stdout lines of `plugin list`, separated from the printing so the
/// empty-listing text is testable without capturing the process's stdout.
///
/// Legacy's human path prints
/// `No plugins installed. Use \`claude plugin install\` to install a plugin.`
/// (`src/cli/handlers/plugins.ts:355`) when there are no installed plugins,
/// no inline plugins and no inline load errors. Rust's listing has only the
/// first dimension, so an empty scan with no diagnostics is the equivalent
/// state; a diagnostic means legacy would have had inline load errors and
/// skipped the notice.
fn plugin_list_stdout(args: &[String]) -> Result<Vec<String>> {
    let mut json_output = false;
    let mut available = false;
    for argument in args {
        match argument.as_str() {
            "--json" => json_output = true,
            "--available" => available = true,
            value if value.starts_with('-') => bail!("unknown plugin list option: {value}"),
            _ => {}
        }
    }
    if available {
        return Ok(vec![plugin_available_text(json_output)?]);
    }
    let (text, diagnostics, errors) = plugin_listing(args)?;
    for diagnostic in &diagnostics {
        eprintln!("{diagnostic}");
    }
    let mut lines = Vec::new();
    if !text.is_empty() {
        lines.push(text);
    } else if diagnostics.is_empty() && errors == 0 {
        lines.push(
            "No plugins installed. Use `claude plugin install` to install a plugin.".to_owned(),
        );
    }
    if errors > 0 {
        bail!("plugin discovery reported {errors} errors");
    }
    Ok(lines)
}

/// Render the installed-plugin listing for both `codeness plugin list` and the
/// interactive `/plugin list`. Returns the stdout text, the diagnostics the CLI
/// still writes to stderr, and the number of diagnostics so the CLI keeps its
/// non-zero exit while the interactive command shows them inline.
pub fn plugin_listing(args: &[String]) -> Result<(String, Vec<String>, usize)> {
    let mut json_output = false;
    let mut paths = Vec::new();
    for argument in args {
        match argument.as_str() {
            "--json" => json_output = true,
            "--available" => {}
            value if value.starts_with('-') => bail!("unknown plugin list option: {value}"),
            value => paths.push(std::path::PathBuf::from(value)),
        }
    }
    let explicit_paths = !paths.is_empty();
    if paths.is_empty() {
        let config_dir = std::env::var_os("CODENESS_CONFIG_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")))
            .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;
        paths.push(config_dir.join("plugins"));
        let cwd = std::env::current_dir()?;
        paths.push(cwd.join(".codeness/plugins"));
        paths.push(cwd.join(".claude/plugins"));
    }
    for path in &paths {
        if !path.is_dir() && explicit_paths {
            bail!("plugin directory does not exist: {}", path.display());
        }
    }
    let existing = paths
        .into_iter()
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    let report = crate::plugins::discover(&existing);
    let diagnostics = report
        .diagnostics
        .iter()
        .map(|diagnostic| format!("{}: {}", diagnostic.path.display(), diagnostic.message))
        .collect::<Vec<_>>();
    if json_output {
        let payload = report
            .diagnostics
            .iter()
            .map(|diagnostic| {
                serde_json::json!({
                    "path": diagnostic.path,
                    "message": diagnostic.message,
                })
            })
            .collect::<Vec<_>>();
        return Ok((
            crate::json::to_string_pretty_js(
                &serde_json::json!({
                    "plugins": report.plugins,
                    "diagnostics": payload,
                }),
                2,
            )?,
            Vec::new(),
            diagnostics.len(),
        ));
    }
    let mut lines = Vec::new();
    for plugin in &report.plugins {
        lines.push(format!(
            "{}\t{}\t{}",
            plugin.name,
            plugin.version.as_deref().unwrap_or("-"),
            plugin.root.display()
        ));
        for component in &plugin.components {
            lines.push(format!(
                "  {}\t{:?}\t{}",
                component.kind, component.availability, component.activation
            ));
        }
    }
    let error_count = diagnostics.len();
    Ok((lines.join("\n"), diagnostics, error_count))
}

/// Render plugins offered by the configured marketplaces.
pub fn plugin_available_text(json_output: bool) -> Result<String> {
    plugin_available_text_in(&plugin_config_home()?, json_output)
}

/// Same, with the config home supplied (see [`plugin_toggle_text_in`]).
///
/// The catalog itself comes from `crate::plugins::available_plugins` — the one
/// reader of `known_marketplaces.json` + each cached manifest
/// (`marketplaceManager.ts:2081-2104` `getMarketplaceCacheOnly` +
/// `loadMarketplacesWithGracefulDegradation`), shared with the session — so a
/// marketplace document this listing shows is one activation can resolve.
///
/// "Installed" is answered by the same resolver activation uses — the
/// `installPath` recorded in `installed_plugins.json`, falling back to a
/// single version directory in `cache/{m}/{p}/` — never by the existence of
/// an `installed/{id}` directory, which no longer exists post-switch. A
/// record whose content a sweep already reaped is not installed, matching
/// legacy's `plugin-cache-miss` (`pluginLoader.ts:2130-2138`).
pub fn plugin_available_text_in(
    config_home: &std::path::Path,
    json_output: bool,
) -> Result<String> {
    crate::plugins::migrate_legacy_install_layout(config_home);
    let available = crate::plugins::available_plugins(config_home)?;
    if json_output {
        let payload = available
            .iter()
            .map(|plugin| {
                serde_json::json!({
                    "name": plugin.name,
                    "id": plugin.id,
                    "marketplace": plugin.marketplace,
                    "version": plugin.version,
                    "description": plugin.description,
                    "installed": plugin.installed,
                })
            })
            .collect::<Vec<_>>();
        return Ok(crate::json::to_string_pretty_js(
            &serde_json::json!({ "plugins": payload }),
            2,
        )?);
    }
    if available.is_empty() {
        return Ok("No available plugins".to_owned());
    }
    let mut lines = vec!["Available plugins:\n".to_owned()];
    for plugin in available {
        lines.push(format!(
            "  {}\t{}\t{}",
            plugin.id,
            plugin.version.as_deref().unwrap_or("-"),
            if plugin.installed {
                "installed"
            } else {
                "available"
            }
        ));
    }
    Ok(lines.join("\n"))
}

fn marketplace_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("add") => {
            println!(
                "{}",
                add_marketplace_text_in(&plugin_config_home()?, &args[1..])?
            );
            return Ok(());
        }
        Some("remove") => {
            if args.len() != 2 {
                bail!("usage: codeness plugin marketplace remove <NAME>");
            }
            println!(
                "{}",
                remove_marketplace_text_in(&plugin_config_home()?, &args[1])?
            );
            return Ok(());
        }
        Some("update") => {
            if args.len() > 2 {
                bail!("usage: codeness plugin marketplace update [NAME]");
            }
            println!(
                "{}",
                update_marketplaces_text(args.get(1).map(String::as_str))?
            );
            return Ok(());
        }
        Some("list") => {}
        _ => {
            bail!(
                "usage: codeness plugin marketplace add <PATH> [--name NAME] | list [--json] | remove <NAME> | update [NAME]"
            )
        }
    }
    println!("{}", marketplace_list_text(&args[1..])?);
    Ok(())
}

/// Render the configured marketplaces for `codeness plugin marketplace list`
/// and the interactive `/plugin marketplace list`.
pub fn marketplace_list_text(args: &[String]) -> Result<String> {
    let mut json_output = false;
    for argument in args {
        match argument.as_str() {
            "--json" => json_output = true,
            value => bail!("unknown marketplace list option: {value}"),
        }
    }
    let path = marketplace_config_path()?;
    let entries = read_marketplaces(&path)?;
    if json_output {
        let values = entries
            .iter()
            .map(|(name, entry)| marketplace_json(name, entry))
            .collect::<Vec<_>>();
        return Ok(crate::json::to_string_pretty_js(&values, 2)?);
    }
    if entries.is_empty() {
        return Ok("No marketplaces configured".to_owned());
    }
    let mut lines = vec!["Configured marketplaces:\n".to_owned()];
    for (name, entry) in entries {
        lines.push(format!("  • {name}"));
        if let Some(source) = entry.get("source") {
            if let Some(description) = marketplace_source_text(source) {
                lines.push(format!("    Source: {description}"));
            }
        }
        lines.push(String::new());
    }
    Ok(lines.join("\n"))
}

/// Remove a marketplace from the configuration, shared by
/// `codeness plugin marketplace remove` and the interactive
/// `/plugin marketplace remove`.
///
/// `crate::plugins::remove_marketplace` is the config half of
/// `removeMarketplaceSource` (`marketplaceManager.ts:1937-1967`): the entry
/// leaves `known_marketplaces.json` first, then the name-keyed cache paths
/// `{marketplacesDir}/{name}` and `{name}.json` go — and only those, so a
/// local marketplace whose `installLocation` is the user's own directory is
/// never touched. After that succeeds, the project/local settings legs run
/// too (`marketplaceManager.ts:1971-2028`): the same `extraKnownMarketplaces`
/// and `enabledPlugins` removals the user-settings leg does, on
/// `{cwd}/.claude/settings.json` and `{cwd}/.claude/settings.local.json` in
/// that order, where the cwd is the session working directory (legacy's
/// `getOriginalCwd()`). Both legs are best-effort by design — like legacy,
/// which logs a settings-write failure and continues — so a failure there
/// never turns a completed removal into a reported error.
fn remove_marketplace_text_in(config_home: &std::path::Path, name: &str) -> Result<String> {
    let project_root = std::env::current_dir().ok();
    remove_marketplace_text_in_at(config_home, project_root.as_deref(), name)
}

/// Same, with the project root supplied. [`remove_marketplace_text_in`]
/// resolves the session cwd (`getOriginalCwd()` in legacy); tests pass a
/// tempdir here so they never depend on the process working directory.
fn remove_marketplace_text_in_at(
    config_home: &std::path::Path,
    project_root: Option<&std::path::Path>,
    name: &str,
) -> Result<String> {
    validate_marketplace_name(name)?;
    crate::plugins::remove_marketplace(config_home, name)?;
    if let Some(project_root) = project_root {
        crate::plugins::cleanup_marketplace_project_settings(project_root, name);
    }
    Ok(format!("Successfully removed marketplace: {name}"))
}

/// Register a local marketplace, shared by `codeness plugin marketplace add`
/// and the interactive `/plugin marketplace add`.
fn add_marketplace_text_in(config_home: &std::path::Path, args: &[String]) -> Result<String> {
    let cwd = std::env::current_dir().ok();
    add_marketplace_text_in_at(config_home, cwd.as_deref(), args)
}

/// Add a marketplace and declare its intent at the requested settings scope.
fn add_marketplace_text_in_at(
    config_home: &std::path::Path,
    cwd: Option<&std::path::Path>,
    args: &[String],
) -> Result<String> {
    let source = args
        .first()
        .context("usage: codeness plugin marketplace add <PATH> [--name NAME]")?;
    let mut requested_name = None;
    let mut scope = "user";
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--name" => {
                index += 1;
                requested_name = Some(args.get(index).context("--name requires a value")?.clone());
            }
            "--scope" => {
                index += 1;
                scope = args
                    .get(index)
                    .map(String::as_str)
                    .context("--scope requires a value")?;
            }
            value
                if value.starts_with("http://")
                    || value.starts_with("https://")
                    || value.contains('@')
                    || (value.contains('/') && !std::path::Path::new(value).exists()) =>
            {
                bail!("remote marketplace add is unavailable in the Rust CLI; use a local path")
            }
            value => bail!("unknown marketplace add option: {value}"),
        }
        index += 1;
    }
    let setting_source = match scope {
        "user" => crate::config::SettingSource::User,
        "project" => crate::config::SettingSource::Project,
        "local" => crate::config::SettingSource::Local,
        other => bail!("Invalid scope '{other}'. Use: user, project, or local"),
    };

    if !std::path::Path::new(source).exists() && looks_like_remote_marketplace(source) {
        return add_remote_marketplace_in_at(
            config_home,
            cwd,
            source,
            requested_name.as_deref(),
            setting_source,
            scope,
        );
    }

    let path = expand_local_path(source)?;
    // The document is read and validated by the same reader every consumer
    // uses — `loadAndCacheMarketplace` parses before anything is registered
    // (`marketplaceManager.ts:1433-1749`) and later readers go through
    // `readCachedMarketplace` (`:2058-2074`) — so an unreadable or invalid
    // marketplace.json is never registered. The name comes from the manifest,
    // as it does in legacy; a `--name` that disagrees with it is refused
    // rather than silently renaming the marketplace.
    let manifest = crate::plugins::load_marketplace_manifest(&path)?;
    if let Some(requested) = requested_name.as_deref()
        && requested != manifest.name
    {
        bail!(
            "marketplace name mismatch: manifest declares '{}', requested '{requested}'",
            manifest.name
        );
    }
    let name = manifest.name.clone();
    // Source-idempotency first (`marketplaceManager.ts:1833-1842`): the same
    // document re-added answers "already configured", while a different
    // document under the same name is refused instead of being silently
    // overwritten. The comparison basis is the canonicalized INPUT path --
    // the same value `add_local_marketplace` records as installLocation
    // (`parseMarketplaceInput.ts:126-135`).
    let canonical = path
        .canonicalize()
        .with_context(|| format!("could not resolve {}", path.display()))?;
    let normalized_path = crate::sandbox::host_normalize(&path.to_string_lossy(), cfg!(windows));
    let declared_path = std::path::PathBuf::from(
        normalized_path
            .strip_prefix(r"\\?\")
            .unwrap_or(&normalized_path)
            .to_owned(),
    );
    if let Some(existing) = crate::plugins::read_known_marketplaces(config_home)?.get(&name) {
        let recorded = existing
            .install_location
            .canonicalize()
            .unwrap_or_else(|_| existing.install_location.clone());
        if recorded == canonical {
            return declare_marketplace_at_scope(
                config_home,
                cwd,
                &name,
                &declared_path,
                setting_source,
                scope,
                true,
            );
        }
        bail!("Marketplace '{name}' is already configured with a different source");
    }
    crate::plugins::add_local_marketplace(config_home, &path, Some(&name))?;
    declare_marketplace_at_scope(
        config_home,
        cwd,
        &name,
        &declared_path,
        setting_source,
        scope,
        false,
    )
}

fn declare_marketplace_at_scope(
    config_home: &std::path::Path,
    cwd: Option<&std::path::Path>,
    name: &str,
    path: &std::path::Path,
    source: crate::config::SettingSource,
    scope: &str,
    already_materialized: bool,
) -> Result<String> {
    declare_marketplace_value_at_scope(
        config_home,
        cwd,
        name,
        serde_json::json!({"source": "directory", "path": path.to_string_lossy()}),
        source,
        scope,
        already_materialized,
    )
}

fn declare_marketplace_value_at_scope(
    config_home: &std::path::Path,
    cwd: Option<&std::path::Path>,
    name: &str,
    source_value: serde_json::Value,
    source: crate::config::SettingSource,
    scope: &str,
    already_materialized: bool,
) -> Result<String> {
    let paths = plugin_settings_paths(
        config_home,
        cwd.context("cannot resolve the marketplace settings cwd")?,
    );
    let settings = crate::config::load_settings_with_errors(
        &paths,
        &[source],
        &crate::config::PolicySources::default(),
        None,
    )
    .settings;
    let mut declarations = settings
        .get("extraKnownMarketplaces")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    declarations.insert(name.to_owned(), serde_json::json!({"source": source_value}));
    crate::config::update_settings_for_source(
        &paths,
        source,
        &serde_json::json!({"extraKnownMarketplaces": declarations}),
    )?;
    Ok(if already_materialized {
        format!("Marketplace '{name}' already on disk — declared in {scope} settings")
    } else {
        format!("Successfully added marketplace: {name} (declared in {scope} settings)")
    })
}

fn looks_like_remote_marketplace(value: &str) -> bool {
    value.starts_with("http://")
        || value.starts_with("https://")
        || value.starts_with("git@")
        || (value.contains('/') && !value.starts_with('.') && !value.starts_with('~'))
}

/// Register a remote (URL or git) marketplace, with the config home supplied.
///
/// The cache layout is the one `crate::plugins::marketplace_cache_dir` names —
/// `{pluginsDir}/marketplaces/{name}` or `{name}.json`
/// (`marketplaceManager.ts:1709`, `:1256-1432`) — so a clone fetched here is
/// deleted by [`remove_marketplace_text_in`] exactly like a marketplace
/// legacy materialized.
fn add_remote_marketplace_in_at(
    config_home: &std::path::Path,
    cwd: Option<&std::path::Path>,
    source: &str,
    requested_name: Option<&str>,
    setting_source: crate::config::SettingSource,
    scope: &str,
) -> Result<String> {
    let (kind, location, ref_name, repo_name) = parse_remote_marketplace(source)?;
    let config_path = crate::plugins::known_marketplaces_path(config_home);
    let mut config = read_marketplace_map(&config_path)?;
    let cache_root = crate::plugins::marketplace_cache_dir(config_home);
    std::fs::create_dir_all(&cache_root)?;
    let temp = cache_root.join(format!(".add-{}-{}", std::process::id(), unix_timestamp()));

    let (manifest, default_name, final_kind) = if kind == "url" {
        let parsed = reqwest::Url::parse(&location)?;
        if parsed.username() != "" {
            bail!("marketplace URL cannot contain embedded credentials");
        }
        let response = reqwest::blocking::Client::new()
            .get(parsed)
            .send()
            .context("could not download marketplace URL")?;
        let status = response.status();
        let bytes = response.bytes()?;
        if !status.is_success() {
            bail!("marketplace URL returned HTTP {status}");
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).context("marketplace URL did not return valid JSON")?;
        if !value.is_object() {
            bail!("marketplace URL must return a JSON object");
        }
        std::fs::write(temp.with_extension("json"), &bytes)?;
        let name = requested_name
            .map(str::to_owned)
            .or_else(|| {
                value
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .context("marketplace JSON has no name; use --name")?;
        (value, name, "url")
    } else {
        let mut command = std::process::Command::new("git");
        command.args(["clone", "--depth", "1"]);
        if let Some(ref_name) = ref_name.as_deref() {
            command.args(["--branch", ref_name]);
        }
        command
            .arg(&location)
            .arg(&temp)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "");
        let output = command
            .output()
            .context("remote marketplace add requires git installed")?;
        if !output.status.success() {
            bail!(
                "git clone failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let nested = temp.join(".claude-plugin").join("marketplace.json");
        let flat = temp.join("marketplace.json");
        let manifest_path = if nested.is_file() {
            nested
        } else if flat.is_file() {
            flat
        } else {
            bail!("cloned marketplace is missing marketplace.json");
        };
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)
                .context("cloned marketplace manifest is invalid JSON")?;
        let name = requested_name
            .map(str::to_owned)
            .or_else(|| {
                value
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .context("cloned marketplace has no name; use --name")?;
        (value, name, "git")
    };
    validate_marketplace_name(&default_name)?;
    let name = default_name;
    if config.contains_key(&name) {
        bail!("Marketplace '{name}' is already configured");
    }
    let final_location = if final_kind == "url" {
        cache_root.join(format!("{name}.json"))
    } else {
        cache_root.join(&name)
    };
    if final_location.exists() {
        bail!(
            "marketplace cache already exists: {}",
            final_location.display()
        );
    }
    let source_value = if final_kind == "url" {
        serde_json::json!({"source":"url","url":location})
    } else if let Some(repo) = repo_name {
        serde_json::json!({"source":"github","repo":repo, "ref": ref_name})
    } else {
        serde_json::json!({"source":"git","url":location, "ref": ref_name})
    };
    let entry = serde_json::json!({
        "source": source_value,
        "installLocation": final_location,
        "lastUpdated": unix_timestamp().to_string(),
    });
    let staged = if final_kind == "url" {
        temp.with_extension("json")
    } else {
        temp.clone()
    };
    std::fs::rename(&staged, &final_location)?;
    config.insert(name.clone(), entry);
    if let Err(error) = write_marketplace_map(&config_path, &serde_json::Value::Object(config)) {
        if final_location.is_dir() {
            let _ = std::fs::remove_dir_all(&final_location);
        } else {
            let _ = std::fs::remove_file(&final_location);
        }
        return Err(error);
    }
    // Keep the parsed manifest live in this path so malformed or non-object
    // responses cannot be registered. It also documents the validation step.
    let _ = manifest;
    declare_marketplace_value_at_scope(
        config_home,
        cwd,
        &name,
        source_value,
        setting_source,
        scope,
        false,
    )
}

fn parse_remote_marketplace(
    source: &str,
) -> Result<(&'static str, String, Option<String>, Option<String>)> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let (url, ref_name) = source
            .split_once('#')
            .map(|(url, ref_name)| (url.to_owned(), Some(ref_name.to_owned())))
            .unwrap_or_else(|| (source.to_owned(), None));
        let is_git = url.ends_with(".git") || url.contains("/_git/");
        return Ok((if is_git { "git" } else { "url" }, url, ref_name, None));
    }
    if source.starts_with("git@") {
        let (url, ref_name) = source
            .split_once('#')
            .map(|(url, ref_name)| (url.to_owned(), Some(ref_name.to_owned())))
            .unwrap_or_else(|| (source.to_owned(), None));
        return Ok(("git", url, ref_name, None));
    }
    let (repo, ref_name) = source
        .split_once('#')
        .or_else(|| source.split_once('@'))
        .map(|(repo, ref_name)| (repo.to_owned(), Some(ref_name.to_owned())))
        .unwrap_or_else(|| (source.to_owned(), None));
    if repo.split('/').count() == 2
        && repo
            .chars()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, '/' | '-' | '_' | '.'))
    {
        return Ok((
            "github",
            format!("https://github.com/{repo}.git"),
            ref_name,
            Some(repo),
        ));
    }
    bail!("unsupported remote marketplace source: {source}")
}

fn expand_local_path(value: &str) -> Result<std::path::PathBuf> {
    let path = if value == "~" {
        crate::config::home_dir().context("cannot locate the home directory")?
    } else if value.starts_with("~/") || value.starts_with("~\\") {
        let home = crate::config::home_dir().context("cannot locate the home directory")?;
        home.join(value[2..].replace('\\', std::path::MAIN_SEPARATOR_STR))
    } else {
        std::path::PathBuf::from(value)
    };
    path.canonicalize()
        .with_context(|| format!("could not resolve marketplace path {}", path.display()))
}

fn update_marketplaces_text(name: Option<&str>) -> Result<String> {
    let path = marketplace_config_path()?;
    let object = read_marketplace_map(&path)?;
    let names = match name {
        Some(name) => {
            validate_marketplace_name(name)?;
            if !object.contains_key(name) {
                bail!("Marketplace '{name}' not found");
            }
            vec![name.to_owned()]
        }
        None => {
            let mut names = object.keys().cloned().collect::<Vec<_>>();
            names.sort();
            names
        }
    };
    if names.is_empty() {
        return Ok("No marketplaces configured".to_owned());
    }

    let mut updated = 0usize;
    let mut failures = Vec::new();
    let mut lines = Vec::new();
    let mut next = object;
    for name in names {
        match update_one_marketplace(&name, next.get(&name)) {
            Ok(()) => {
                if let Some(entry) = next.get_mut(&name) {
                    if let Some(object) = entry.as_object_mut() {
                        object.insert(
                            "lastUpdated".into(),
                            serde_json::Value::String(unix_timestamp().to_string()),
                        );
                    }
                }
                updated += 1;
                lines.push(format!("Successfully updated marketplace: {name}"));
            }
            Err(error) => failures.push(format!("{name}: {error:#}")),
        }
    }
    if updated > 0 {
        write_marketplace_map(&path, &serde_json::Value::Object(next))?;
    }
    if !failures.is_empty() {
        bail!(
            "marketplace update failed for {} entr{}:\n{}",
            failures.len(),
            if failures.len() == 1 { "y" } else { "ies" },
            failures.join("\n")
        );
    }
    Ok(lines.join("\n"))
}

fn update_one_marketplace(name: &str, entry: Option<&serde_json::Value>) -> Result<()> {
    let entry = entry.context("marketplace entry disappeared")?;
    let source = entry
        .get("source")
        .and_then(serde_json::Value::as_object)
        .context("marketplace entry is missing source")?;
    let kind = source
        .get("source")
        .and_then(serde_json::Value::as_str)
        .context("marketplace source is missing source kind")?;
    let location = entry
        .get("installLocation")
        .and_then(serde_json::Value::as_str)
        .context("marketplace entry is missing installLocation")?;
    if kind == "url" {
        return update_url_marketplace(name, source, location);
    }
    if !matches!(kind, "git" | "github") {
        bail!("marketplace '{name}' uses source '{kind}', which has no Rust update implementation");
    }
    let path = std::path::PathBuf::from(location);
    if !path.is_dir() {
        bail!("marketplace installLocation is not a directory: {location}");
    }
    let cache_root = marketplace_config_path()?
        .parent()
        .context("marketplace config has no parent")?
        .join("marketplaces");
    let canonical_root = cache_root.canonicalize().with_context(|| {
        format!(
            "marketplace cache root does not exist: {}",
            cache_root.display()
        )
    })?;
    let canonical_path = path
        .canonicalize()
        .with_context(|| format!("marketplace installLocation does not exist: {location}"))?;
    if !canonical_path.starts_with(&canonical_root) || canonical_path == canonical_root {
        bail!("marketplace installLocation is outside the Rust cache directory");
    }

    let mut command = std::process::Command::new("git");
    command
        .args([
            "-C",
            canonical_path.to_string_lossy().as_ref(),
            "pull",
            "--ff-only",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "");
    let output = command
        .output()
        .context("marketplace update requires git installed")?;
    if !output.status.success() {
        bail!(
            "git pull failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn update_url_marketplace(
    name: &str,
    source: &serde_json::Map<String, serde_json::Value>,
    location: &str,
) -> Result<()> {
    let url = source
        .get("url")
        .and_then(serde_json::Value::as_str)
        .context("URL marketplace source is missing url")?;
    let parsed =
        reqwest::Url::parse(url).with_context(|| format!("invalid marketplace URL: {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.username() != "" {
        bail!("marketplace URL must be an http(s) URL without embedded credentials");
    }

    let config_path = marketplace_config_path()?;
    let cache_root = config_path
        .parent()
        .context("marketplace config has no parent")?
        .join("marketplaces");
    let cache_root = cache_root.canonicalize().with_context(|| {
        format!(
            "marketplace cache root does not exist: {}",
            cache_root.display()
        )
    })?;
    let destination = std::path::PathBuf::from(location);
    let destination = if destination.is_absolute() {
        destination
    } else {
        cache_root.join(destination)
    };
    let parent = destination
        .parent()
        .context("marketplace URL installLocation has no parent")?;
    let parent = parent.canonicalize().with_context(|| {
        format!(
            "marketplace install directory does not exist: {}",
            parent.display()
        )
    })?;
    if !parent.starts_with(&cache_root) {
        bail!("marketplace installLocation is outside the Rust cache directory");
    }

    let mut request = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?
        .get(parsed);
    if let Some(headers) = source.get("headers").and_then(serde_json::Value::as_object) {
        for (name, value) in headers {
            let header_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid marketplace header name: {name}"))?;
            let header_value = value
                .as_str()
                .context("marketplace header values must be strings")?
                .parse::<reqwest::header::HeaderValue>()
                .with_context(|| format!("invalid marketplace header value: {name}"))?;
            request = request.header(header_name, header_value);
        }
    }
    let response = request
        .send()
        .with_context(|| format!("could not download marketplace '{name}'"))?;
    let status = response.status();
    let bytes = response.bytes()?;
    if !status.is_success() {
        bail!("marketplace URL returned HTTP {status}");
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).context("marketplace URL did not return valid JSON")?;
    if !value.is_object() {
        bail!("marketplace URL must return a JSON object");
    }

    let temporary = destination.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, &destination).or_else(|error| {
        if destination.exists() {
            std::fs::remove_file(&destination)?;
            std::fs::rename(&temporary, &destination)
        } else {
            Err(error)
        }
    })?;
    Ok(())
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn validate_marketplace_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
    {
        bail!("marketplace name must be a safe identifier");
    }
    Ok(())
}

fn marketplace_config_path() -> Result<std::path::PathBuf> {
    // The config home, then the plugins.rs helper for the state file. Content
    // layout is *not* resolved here: `known_marketplaces.json` and
    // `installed_plugins.json` are state, and both modules must agree on where
    // they live, so the path comes from `plugins.rs` rather than being spelled
    // out a second time (that duplication is what let `commands.rs` keep
    // writing `{CODENESS_CONFIG_DIR}/plugins` while activation read the
    // `CLAUDE_CODE_PLUGIN_CACHE_DIR` override).
    let root = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")))
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;
    Ok(crate::plugins::known_marketplaces_path(&root))
}

fn read_marketplaces(path: &std::path::Path) -> Result<Vec<(String, serde_json::Value)>> {
    let value = read_marketplace_value(path)?;
    let object = value
        .as_object()
        .context("marketplace configuration must be a JSON object")?;
    let mut entries = object
        .iter()
        .map(|(name, entry)| (name.clone(), entry.clone()))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

fn read_marketplace_map(
    path: &std::path::Path,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    Ok(read_marketplace_value(path)?
        .as_object()
        .context("marketplace configuration must be a JSON object")?
        .clone())
}

fn read_marketplace_value(path: &std::path::Path) -> Result<serde_json::Value> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({}));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    Ok(serde_json::from_str(&contents)
        .with_context(|| format!("invalid marketplace configuration {}", path.display()))?)
}

fn write_marketplace_map(path: &std::path::Path, value: &serde_json::Value) -> Result<()> {
    let parent = path.parent().context("marketplace config has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(
        &temporary,
        crate::json::to_string_pretty_js(value, 2)?.into_bytes(),
    )?;
    std::fs::rename(&temporary, path).or_else(|error| {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temporary, path)
        } else {
            Err(error)
        }
    })?;
    Ok(())
}

fn marketplace_json(name: &str, entry: &serde_json::Value) -> serde_json::Value {
    let source = entry.get("source").cloned().unwrap_or_default();
    let mut value = serde_json::Map::new();
    value.insert("name".into(), serde_json::Value::String(name.to_owned()));
    if let Some(kind) = source.get("source").and_then(serde_json::Value::as_str) {
        value.insert("source".into(), kind.into());
        let key = match kind {
            "github" => "repo",
            "git" | "url" => "url",
            "directory" | "file" => "path",
            _ => "",
        };
        if !key.is_empty() {
            if let Some(detail) = source.get(key) {
                value.insert(key.into(), detail.clone());
            }
        }
    }
    if let Some(location) = entry.get("installLocation") {
        value.insert("installLocation".into(), location.clone());
    }
    serde_json::Value::Object(value)
}

fn marketplace_source_text(source: &serde_json::Value) -> Option<String> {
    let kind = source.get("source")?.as_str()?;
    let key = match kind {
        "github" => "repo",
        "git" | "url" => "url",
        "directory" | "file" => "path",
        _ => return Some(kind.to_owned()),
    };
    source
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(|detail| {
            let label = match kind {
                "github" => "GitHub",
                "git" => "Git",
                "url" => "URL",
                "directory" => "Directory",
                "file" => "File",
                _ => kind,
            };
            format!("{label} ({detail})")
        })
}

fn ssh_command(args: &GenericArgs) -> Result<()> {
    let mut host = None;
    let mut directory = None;
    let mut prompt = Vec::new();
    let mut forwarded = Vec::<String>::new();
    let mut index = 0;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "-p" | "--print" => {
                index += 1;
                prompt.push(
                    args.args
                        .get(index)
                        .context("ssh --print requires a prompt")?
                        .clone(),
                );
            }
            "--model" | "--resume" | "--permission-mode" => {
                let flag = args.args[index].clone();
                index += 1;
                let value = args
                    .args
                    .get(index)
                    .context(format!("{flag} requires a value"))?
                    .clone();
                forwarded.push(flag);
                forwarded.push(value);
            }
            "--continue" | "-c" | "--dangerously-skip-permissions" => {
                forwarded.push(args.args[index].clone());
            }
            value if value.starts_with('-') => bail!("unknown ssh option: {value}"),
            value if host.is_none() => host = Some(value.to_owned()),
            value if directory.is_none() => directory = Some(value.to_owned()),
            value => prompt.push(value.to_owned()),
        }
        index += 1;
    }
    let host = host.context("usage: codeness ssh <HOST> [DIR] -p <PROMPT>")?;
    if prompt.is_empty() {
        bail!("interactive ssh mode is not migrated; use `codeness ssh HOST [DIR] -p PROMPT`");
    }
    validate_ssh_target(&host)?;
    if let Some(directory) = &directory {
        validate_remote_shell_argument(directory)?;
    }
    let remote_command =
        build_remote_codeness_command(directory.as_deref(), &forwarded, &prompt.join(" "))?;
    let status = std::process::Command::new("ssh")
        .arg(&host)
        .arg("--")
        .arg(remote_command)
        .status()
        .context("SSH requires the system ssh client")?;
    if !status.success() {
        bail!("remote codeness exited with {status}");
    }
    Ok(())
}

fn validate_ssh_target(value: &str) -> Result<()> {
    if value.is_empty()
        || value.chars().any(|character| {
            character.is_control() || character.is_whitespace() || matches!(character, '\'' | '"')
        })
    {
        bail!("ssh host must not contain whitespace, quotes, or control characters");
    }
    Ok(())
}

fn validate_remote_shell_argument(value: &str) -> Result<()> {
    if value.is_empty() || value.contains('\0') {
        bail!("remote directory must be nonempty and must not contain NUL");
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn build_remote_codeness_command(
    directory: Option<&str>,
    forwarded: &[String],
    prompt: &str,
) -> Result<String> {
    let mut command = String::new();
    if let Some(directory) = directory {
        command.push_str("cd -- ");
        command.push_str(&shell_quote(directory));
        command.push_str(" && ");
    }
    command.push_str("codeness -p");
    for argument in forwarded {
        command.push(' ');
        command.push_str(&shell_quote(argument));
    }
    command.push(' ');
    command.push_str(&shell_quote(prompt));
    Ok(command)
}

pub fn config_command(args: &GenericArgs) -> Result<()> {
    let action = args.args.first().map(String::as_str).unwrap_or("show");
    if matches!(action, "language" | "locale" | "ui-language") {
        return language_command(&args.args[1..]);
    }
    if args.args.len() > 1 || (action.starts_with('-') && action != "--show") {
        bail!("usage: codeness config [show|path]");
    }
    let config_dir = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(crate::config::home_dir)
        .map(|path| {
            if std::env::var_os("CODENESS_CONFIG_DIR").is_some() {
                path
            } else {
                path.join(".codeness")
            }
        })
        .ok_or_else(|| {
            anyhow::anyhow!("cannot locate the home directory; set CODENESS_CONFIG_DIR")
        })?;
    let config_path = config_dir.join("config.json");

    match action {
        "path" => {
            println!("{}", config_path.display());
            Ok(())
        }
        "show" | "--show" | "details" => {
            println!("CodeNess configuration");
            println!("config directory: {}", config_dir.display());
            println!("config file: {}", config_path.display());
            if !config_path.is_file() {
                println!("config file status: missing (defaults are in use)");
                return Ok(());
            }
            println!("config file status: present");
            let contents = std::fs::read_to_string(&config_path)?;
            let value: serde_json::Value = serde_json::from_str(&contents)
                .map_err(|error| anyhow::anyhow!("invalid configuration JSON: {error}"))?;
            print_safe_config_values(&value);
            Ok(())
        }
        _ => bail!("usage: codeness config [show|path]"),
    }
}

/// Per-invocation view of the effective UI language.
fn current_language_state() -> (crate::i18n::Locale, crate::i18n::LocaleSource) {
    let active_locale = crate::i18n::active_locale();
    let active_source = crate::i18n::active_source();
    let persisted = config::ui_locale_for_settings(settings_override_argument().as_deref());
    let locale = active_locale
        .or(persisted)
        .unwrap_or(crate::i18n::Locale::English);
    let source = active_source.unwrap_or_else(|| {
        if persisted.is_some() {
            crate::i18n::LocaleSource::Settings
        } else {
            crate::i18n::LocaleSource::Default
        }
    });
    (locale, source)
}

fn language_available_text() -> String {
    crate::i18n::I18n::available_locales()
        .into_iter()
        .map(|locale| format!("{} ({})", locale.code(), locale.native_name()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn language_error(value: &str) -> String {
    format!(
        "Unknown language: {value}. Supported languages: {}",
        language_available_text()
    )
}

/// Human report for `codeness config language`.
///
/// This is the one production surface that renders translated labels, so its
/// data fields (codes and source names) stay machine-stable English while the
/// surrounding sentences come from the active locale's catalog.
fn language_report_text(
    locale: crate::i18n::Locale,
    source: crate::i18n::LocaleSource,
) -> Result<String> {
    let i18n = crate::i18n::I18n::with_locale(locale)?;
    let available = language_available_text();
    Ok(format!(
        "{}\n{}\n{}",
        i18n.t_with(
            "language.current",
            &[("locale", locale.native_name()), ("code", locale.code())],
        ),
        i18n.t_with("language.source", &[("source", source.as_str())]),
        i18n.t_with("language.available", &[("locales", available.as_str())]),
    ))
}

/// Stable machine-readable form. Keys and identifiers are never translated.
fn language_json_value(
    locale: crate::i18n::Locale,
    source: crate::i18n::LocaleSource,
) -> serde_json::Value {
    serde_json::json!({
        "locale": locale.code(),
        "name": locale.native_name(),
        "source": source.as_str(),
        "available": crate::i18n::I18n::available_locales()
            .into_iter()
            .map(|candidate| serde_json::json!({
                "code": candidate.code(),
                "name": candidate.native_name(),
            }))
            .collect::<Vec<_>>(),
    })
}

fn language_list_text() -> String {
    let (current, _) = current_language_state();
    let mut lines = vec!["Available UI languages:".to_owned()];
    for locale in crate::i18n::I18n::available_locales() {
        let marker = if locale == current { "*" } else { " " };
        lines.push(format!(
            " {marker} {:<6} {}",
            locale.code(),
            locale.native_name()
        ));
    }
    lines.join("\n")
}

/// `codeness config language [show|list|json|<code>]`.
///
/// Reports the effective locale and source, or persists a new `uiLanguage`
/// value to the native user settings file and applies it to the live process.
fn language_command(arguments: &[String]) -> Result<()> {
    if arguments.len() > 1 {
        bail!("usage: codeness config language [list|json|<locale>]");
    }
    let (current, source) = current_language_state();
    let action = arguments.first().map(String::as_str).unwrap_or("show");
    match action {
        "show" | "status" => {
            println!("{}", language_report_text(current, source)?);
            Ok(())
        }
        "list" => {
            println!("{}", language_list_text());
            Ok(())
        }
        "json" => {
            println!(
                "{}",
                crate::json::stringify_js(&language_json_value(current, source))
            );
            Ok(())
        }
        value => {
            let locale = value
                .parse::<crate::i18n::Locale>()
                .map_err(|_| anyhow::anyhow!(language_error(value)))?;
            let paths = config::SettingsPaths::resolve_with_settings(
                settings_override_argument().as_deref(),
            )?;
            config::persist_ui_locale(&paths, locale)?;
            crate::i18n::set_active_locale(locale, crate::i18n::LocaleSource::Runtime)?;
            let i18n = crate::i18n::I18n::with_locale(locale)?;
            println!(
                "{}",
                i18n.t_with(
                    "language.changed",
                    &[("locale", locale.native_name()), ("code", locale.code())],
                )
            );
            Ok(())
        }
    }
}

pub fn provider_command(args: &GenericArgs) -> Result<()> {
    let path = rust_config_file_path()?;
    let mut config = read_json_object_or_default(&path)?;
    let current_id = config
        .get("current_provider_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let providers = config
        .entry("providers")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let providers = providers
        .as_array_mut()
        .context("providers must be an array in Rust configuration")?;
    match args.args.first().map(String::as_str) {
        None => {
            if providers.is_empty() {
                println!("No providers configured.");
                return Ok(());
            }
            println!("Providers:");
            for (index, provider) in providers.iter().enumerate() {
                let id = provider
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<invalid>");
                let format = provider
                    .get("api_format")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                let name = provider
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(id);
                let marker = (current_id.as_deref() == Some(id))
                    .then_some(" *")
                    .unwrap_or("");
                println!("  #{:03} {} · {}{}", index + 1, name, format, marker);
            }
            Ok(())
        }
        Some("info") => {
            let index = current_id
                .as_deref()
                .and_then(|id| {
                    providers.iter().position(|provider| {
                        provider.get("id").and_then(serde_json::Value::as_str) == Some(id)
                    })
                })
                .unwrap_or(0);
            let Some(provider) = providers.get(index) else {
                println!("No provider configured.");
                return Ok(());
            };
            println!(
                "Current provider: {}\nType: {}\nBase URL: {}\nModel: {}",
                provider
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unnamed>"),
                provider
                    .get("api_format")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown"),
                provider
                    .get("base_url")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Not set"),
                provider
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("Not set"),
            );
            Ok(())
        }
        Some("use") if args.args.len() == 2 => {
            let index = provider_index(&args.args[1], providers)?;
            let id = providers[index]
                .get("id")
                .and_then(serde_json::Value::as_str)
                .context("provider is missing id")?
                .to_owned();
            config.insert(
                "current_provider_id".into(),
                serde_json::Value::String(id.clone()),
            );
            write_json_object(&path, &config)?;
            println!("Switched to provider {}", args.args[1]);
            Ok(())
        }
        Some("add") if args.args.len() >= 2 => {
            let format = args.args.get(2).map(String::as_str).unwrap_or("anthropic");
            if !matches!(format, "anthropic" | "openai" | "openai-responses") {
                bail!("provider format must be anthropic, openai, or openai-responses");
            }
            let name_end = if args.args.len() >= 3 {
                args.args.len() - 1
            } else {
                args.args.len()
            };
            let name = args.args[1..name_end].join(" ");
            let id = format!(
                "provider-{}-{}",
                sanitize_provider_id(&name),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis()
            );
            providers.push(serde_json::json!({
                "id": id,
                "name": name,
                "api_format": format.replace('-', "_"),
            }));
            if current_id.is_none() {
                config.insert(
                    "current_provider_id".into(),
                    serde_json::Value::String(id.clone()),
                );
            }
            write_json_object(&path, &config)?;
            println!("Added provider {name}");
            Ok(())
        }
        Some("rename") if args.args.len() >= 3 => {
            let index = provider_index(&args.args[1], providers)?;
            let name = args.args[2..].join(" ");
            if name.trim().is_empty() || name.chars().any(char::is_control) {
                bail!("provider name must be nonempty and have no control characters");
            }
            providers[index]["name"] = serde_json::Value::String(name.clone());
            write_json_object(&path, &config)?;
            println!("Renamed provider to {name}");
            Ok(())
        }
        Some("remove") if args.args.len() == 2 => {
            let index = provider_index(&args.args[1], providers)?;
            let removed = providers.remove(index);
            let removed_id = removed.get("id").and_then(serde_json::Value::as_str);
            if removed_id == current_id.as_deref() {
                let next = providers
                    .first()
                    .and_then(|provider| provider.get("id"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                config.insert("current_provider_id".into(), next);
            }
            write_json_object(&path, &config)?;
            println!("Removed provider {}", args.args[1]);
            Ok(())
        }
        Some("set") if args.args.len() >= 2 => provider_set_command(&args.args[1..]),
        _ => bail!(
            "usage: codeness provider [info|use <INDEX|ID>|add <NAME> [FORMAT]|rename <INDEX|ID> <NAME>|remove <INDEX|ID>|set <INDEX|ID> [OPTIONS]]"
        ),
    }
}

pub fn provider_command_with_options(args: &GenericArgs, options: &Options) -> Result<()> {
    let catalog = Settings::provider_catalog(options)?;
    match args.args.first().map(String::as_str) {
        None | Some("list") => {
            if catalog.providers.is_empty() {
                println!("No providers configured.");
            } else {
                println!("Providers:");
                for (index, provider) in catalog.providers.iter().enumerate() {
                    let format = provider
                        .provider
                        .map(|kind| kind.as_str().to_owned())
                        .unwrap_or_else(|| match provider.api_format {
                            ApiFormat::Anthropic => "anthropic".into(),
                            ApiFormat::Openai => "openai".into(),
                            ApiFormat::OpenaiResponses => "openai_responses".into(),
                        });
                    let marker = if catalog.current_provider_id.as_deref() == Some(&provider.id) {
                        " *"
                    } else {
                        ""
                    };
                    println!(
                        "  #{:03} {} · {}{}",
                        index + 1,
                        provider.name,
                        format,
                        marker
                    );
                }
            }
            Ok(())
        }
        Some("info") if args.args.len() == 1 => {
            if let Some(provider) = catalog.current().or_else(|| catalog.providers.first()) {
                let format = provider
                    .provider
                    .map(|kind| kind.as_str().to_owned())
                    .unwrap_or_else(|| match provider.api_format {
                        ApiFormat::Anthropic => "anthropic".into(),
                        ApiFormat::Openai => "openai".into(),
                        ApiFormat::OpenaiResponses => "openai_responses".into(),
                    });
                println!(
                    "Current provider: {}\nType: {}\nBase URL: {}\nModel: {}",
                    provider.name,
                    format,
                    provider.base_url.as_deref().unwrap_or("Not set"),
                    provider.model.as_deref().unwrap_or("Not set")
                );
            } else {
                println!("No provider configured.");
            }
            Ok(())
        }
        Some("use") if args.args.len() == 2 => {
            let selected = args.args[1].strip_prefix('#').unwrap_or(&args.args[1]);
            let provider = if let Ok(index) = selected.parse::<usize>() {
                index
                    .checked_sub(1)
                    .and_then(|index| catalog.providers.get(index))
            } else {
                catalog.provider(selected)
            }
            .context("provider was not found")?;
            Settings::select_provider(options, &provider.id)?;
            println!("Switched to provider {}", args.args[1]);
            Ok(())
        }
        _ if catalog.backend == config::ProviderCatalogBackend::Codeness => {
            codeness_provider_command(&args.args)
        }
        _ => provider_command(args),
    }
}

fn codeness_provider_command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("add") if args.len() >= 2 => {
            let name = args[1].as_str();
            let format = args.get(2).map(String::as_str).unwrap_or("anthropic");
            crate::config::codeness_provider_add(name, format, "", "")
        }
        Some("rename") if args.len() >= 3 => {
            let name = args[2..].join(" ");
            crate::config::codeness_provider_rename(&args[1], &name)
        }
        Some("remove") if args.len() == 2 => crate::config::codeness_provider_remove(&args[1]),
        Some("set") if args.len() >= 2 => {
            let target = args[1].as_str();
            let mut name: Option<String> = None;
            let mut format: Option<String> = None;
            let mut base_url: Option<Option<String>> = None;
            let mut model: Option<Option<String>> = None;
            let mut index = 2;
            while index < args.len() {
                let option = args[index].as_str();
                let value = |index: &mut usize, label: &str| -> Result<String> {
                    *index += 1;
                    args.get(*index)
                        .cloned()
                        .with_context(|| format!("{label} requires a value"))
                };
                match option {
                    "--name" => name = Some(value(&mut index, "--name")?),
                    "--format" | "--api-format" => {
                        format = Some(value(&mut index, option)?);
                    }
                    "--base-url" => {
                        let value = value(&mut index, "--base-url")?;
                        base_url = Some((!value.trim().is_empty()).then_some(value));
                    }
                    "--model" => {
                        let value = value(&mut index, "--model")?;
                        model = Some((!value.trim().is_empty()).then_some(value));
                    }
                    "--max-tokens" | "--api-key-env" => bail!(
                        "{option} is not a Codeness provider field; only --name, --format,                          --base-url and --model are stored"
                    ),
                    "--api-key" | "--key" => bail!(
                        "provider API keys are never stored by this command; use /login                          to store a custom endpoint key"
                    ),
                    value => bail!("unknown provider set option: {value}"),
                }
                index += 1;
            }
            if name.is_none() && format.is_none() && base_url.is_none() && model.is_none() {
                bail!("provider set needs at least one option");
            }
            crate::config::codeness_provider_set(
                target,
                name.as_deref(),
                format.as_deref(),
                base_url.as_ref().map(|value| value.as_deref()),
                model.as_ref().map(|value| value.as_deref()),
            )
        }
        _ => bail!(
            "usage: codeness provider [info|use <INDEX|ID>|add <NAME> [FORMAT]|             rename <INDEX|ID> <NAME>|remove <INDEX|ID>|set <INDEX|ID> [--name NAME]              [--format FORMAT] [--base-url URL] [--model MODEL]]"
        ),
    }
}

/// Update non-secret fields on a saved provider profile.
///
/// Provider API keys are deliberately not accepted here.  The Rust settings
/// contract stores only an environment-variable name (`api_key_env`), so a
/// provider can be edited without ever writing a credential to disk.
fn provider_set_command(args: &[String]) -> Result<()> {
    let target = args.first().context(
        "usage: codeness provider set <INDEX|ID> [--name NAME] [--format FORMAT] \
         [--base-url URL] [--model MODEL] [--max-tokens N] [--api-key-env ENV]",
    )?;
    let mut name = None;
    let mut api_format = None;
    let mut base_url = None;
    let mut model = None;
    let mut max_tokens = None;
    let mut api_key_env = None;
    let mut index = 1;
    while index < args.len() {
        let option = args[index].as_str();
        let value = |index: &mut usize, label: &str| -> Result<String> {
            *index += 1;
            args.get(*index)
                .cloned()
                .with_context(|| format!("{label} requires a value"))
        };
        match option {
            "--name" => name = Some(value(&mut index, "--name")?),
            "--format" | "--api-format" => {
                api_format = Some(normalize_provider_format(&value(&mut index, option)?)?)
            }
            "--base-url" => {
                let value = value(&mut index, "--base-url")?;
                if value.trim().is_empty() {
                    base_url = Some(None);
                } else {
                    validate_provider_base_url(&value)?;
                    base_url = Some(Some(value));
                }
            }
            "--model" => {
                let value = value(&mut index, "--model")?;
                if value.chars().any(char::is_control) {
                    bail!("provider model must not contain control characters");
                } else {
                    model = Some((!value.trim().is_empty()).then_some(value));
                }
            }
            "--max-tokens" => {
                let value = value(&mut index, "--max-tokens")?;
                max_tokens = Some(if value.trim().is_empty() {
                    None
                } else {
                    let parsed = value
                        .parse::<u32>()
                        .with_context(|| "--max-tokens must be a positive integer")?;
                    if parsed == 0 {
                        bail!("--max-tokens must be greater than zero");
                    }
                    Some(parsed)
                });
            }
            "--api-key-env" => {
                let value = value(&mut index, "--api-key-env")?;
                if value.trim().is_empty() {
                    api_key_env = Some(None);
                } else {
                    validate_api_key_env_name(&value)?;
                    api_key_env = Some(Some(value));
                }
            }
            "--api-key" | "--key" => {
                bail!(
                    "provider API keys are never stored; set the provider's --api-key-env \
                     and export that environment variable"
                );
            }
            value => bail!("unknown provider set option: {value}"),
        }
        index += 1;
    }
    if name.is_none()
        && api_format.is_none()
        && base_url.is_none()
        && model.is_none()
        && max_tokens.is_none()
        && api_key_env.is_none()
    {
        bail!(
            "usage: codeness provider set <INDEX|ID> [--name NAME] [--format FORMAT] \
             [--base-url URL] [--model MODEL] [--max-tokens N] [--api-key-env ENV]"
        );
    }

    let path = rust_config_file_path()?;
    let mut config = read_json_object_or_default(&path)?;
    let providers = config
        .entry("providers")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let providers = providers
        .as_array_mut()
        .context("providers must be an array in Rust configuration")?;
    let index = provider_index(target, providers)?;
    let provider = providers
        .get_mut(index)
        .context("provider not found")?
        .as_object_mut()
        .context("provider must be an object")?;

    if let Some(value) = name {
        let trimmed = value.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            bail!("provider name must be nonempty and have no control characters");
        }
        provider.insert("name".into(), serde_json::Value::String(trimmed.to_owned()));
    }
    if let Some(value) = api_format {
        provider.insert("api_format".into(), serde_json::Value::String(value));
    }
    if let Some(value) = base_url {
        provider.insert(
            "base_url".into(),
            value.map_or(serde_json::Value::Null, serde_json::Value::String),
        );
    }
    if let Some(value) = model {
        match value {
            Some(model) => {
                let model = model.trim().to_owned();
                provider.insert("model".into(), serde_json::Value::String(model.clone()));
                remember_saved_model(provider, &model)?;
            }
            None => {
                provider.insert("model".into(), serde_json::Value::Null);
            }
        }
    }
    if let Some(value) = max_tokens {
        provider.insert(
            "max_tokens".into(),
            value.map_or(serde_json::Value::Null, serde_json::Value::from),
        );
    }
    if let Some(value) = api_key_env {
        provider.insert(
            "api_key_env".into(),
            value.map_or(serde_json::Value::Null, serde_json::Value::String),
        );
    }
    let label = provider
        .get("name")
        .and_then(serde_json::Value::as_str)
        .or_else(|| provider.get("id").and_then(serde_json::Value::as_str))
        .unwrap_or(target)
        .to_owned();
    write_json_object(&path, &config)?;
    println!("Updated provider {label}");
    Ok(())
}

/// Keep `saved_models` in step with a model chosen through `provider set`.
/// Legacy's provider editor appends the submitted model to the provider's saved
/// list (`provider-ui.tsx:341-346`), and the Codeness backend already does this in
/// `codeness_config::set_provider`; the native backend previously changed only
/// `model`, so switching away made the old value disappear from `/model`.
fn remember_saved_model(
    provider: &mut serde_json::Map<String, serde_json::Value>,
    model: &str,
) -> Result<()> {
    if !provider.contains_key("saved_models") {
        if let Some(legacy) = provider.remove("savedModels") {
            provider.insert("saved_models".into(), legacy);
        }
    }
    let models = provider
        .entry("saved_models")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
        .context("saved_models must be an array")?;
    if !models.iter().any(|entry| entry.as_str() == Some(model)) {
        models.push(serde_json::Value::String(model.to_owned()));
    }
    Ok(())
}

fn normalize_provider_format(value: &str) -> Result<String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok("anthropic".into()),
        "openai" | "openai-chat" | "openai-chat-completions" => Ok("openai".into()),
        "openai-responses" | "openai_responses" | "responses" => Ok("openai_responses".into()),
        other => {
            bail!("provider format must be anthropic, openai, or openai-responses (got {other})")
        }
    }
}

fn validate_provider_base_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).context("provider base URL must be an absolute URL")?;
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("provider base URL cannot contain credentials, a query, or a fragment");
    }
    if url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
            ))
    {
        bail!("provider base URL must use HTTPS (HTTP is allowed only for localhost)");
    }
    Ok(())
}

fn validate_api_key_env_name(value: &str) -> Result<()> {
    if value.is_empty()
        || !value.chars().all(|character| {
            character.is_ascii_uppercase() || character.is_ascii_digit() || character == '_'
        })
    {
        bail!("api-key-env must be an uppercase environment variable name");
    }
    Ok(())
}

/// Render the status report for one specific session, or for no session at all.
///
/// Legacy's `src/components/Settings/Status.tsx` shows the live process session
/// (`getSessionId()`), so what it prints always describes the conversation this
/// process is actually running. [`status_text`] instead resolves through
/// `SessionLocator::latest_for_cwd`, which ranks by the persisted `updated_at`;
/// after `/resume <older>`, or with `--no-session-persistence`, the two differ
/// and the report confidently names some other session's id, title, tag and
/// message count. Holding the rendering here lets a caller that knows its live
/// session pass it in without changing what a caller holding only a cwd sees.
pub fn status_text_for_session(session: Option<&crate::session::Session>) -> Result<String> {
    let mut lines = vec![
        format!("CodeNess {}", env!("CARGO_PKG_VERSION")),
        format!("working directory: {}", std::env::current_dir()?.display()),
    ];
    if let Some(session) = session {
        lines.push(format!("session: {}", session.id));
        lines.push(format!(
            "title: {}",
            session.name.as_deref().unwrap_or("(unnamed)")
        ));
        lines.push(format!(
            "tag: {}",
            session.metadata.tag.as_deref().unwrap_or("(none)")
        ));
        lines.push(format!("messages: {}", session.messages.len()));
        lines.push(format!("updated_at: {}", session.updated_at));
    } else {
        lines.push("session: none".into());
    }
    let config = rust_config_file_path()?;
    if let Some(value) = std::fs::read_to_string(&config)
        .ok()
        .and_then(|contents| serde_json::from_str::<serde_json::Value>(&contents).ok())
    {
        let provider = value
            .get("current_provider_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("(default)");
        lines.push(format!("provider: {provider}"));
    } else {
        lines.push("provider: (default)".into());
    }
    Ok(lines.join("\n"))
}

/// The `codeness status` subcommand's report: a standalone invocation has no
/// live process session, so it describes the newest record for this directory.
/// The in-session `/status` slash command must NOT use this — it passes its
/// live `state.session` to [`status_text_for_session`] instead.
pub fn status_text() -> Result<String> {
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let session = crate::session::SessionLocator::new(paths.data_dir)?
        .latest_for_cwd(&std::env::current_dir()?)?;
    status_text_for_session(session.as_ref())
}

fn status_command(args: &GenericArgs) -> Result<()> {
    if !args.args.is_empty() {
        bail!("usage: codeness status");
    }
    println!("{}", status_text()?);
    Ok(())
}

/// The text summary `/context` prints above the markdown panel.
///
/// The `message text only, excludes tool results` line is the F12 fix
/// (`docs/rust-rewrite/PARTIAL_INPUT_AUDIT.md`): the number is
/// `rough_token_count` over `messages[].content`, plain text with no tool
/// results, while the panel's `Messages` row counts every rich block. Calling
/// it "estimated tokens" invited the reader to compare it with the table total
/// and see a disagreement of the whole tool-result payload. It is relabelled
/// rather than deleted because the counts beside it — `rich blocks`,
/// `tool calls`, `tool results` — are the only place those numbers appear.
pub fn context_text(session: &crate::session::Session) -> String {
    let message_chars = session
        .messages
        .iter()
        .map(|message| message.content.chars().count())
        .sum::<usize>();
    let rich_blocks = session
        .rich_history
        .iter()
        .map(|message| message.content.len())
        .sum::<usize>();
    let tool_calls = session
        .rich_history
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| matches!(block, crate::api::ContentBlock::ToolUse(_)))
        .count();
    let message_text_tokens = crate::compact::rough_token_count(
        &session
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let user_messages = session
        .messages
        .iter()
        .filter(|message| message.role == "user")
        .count();
    let assistant_messages = session
        .messages
        .iter()
        .filter(|message| message.role == "assistant")
        .count();
    let system_messages = session
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .count();
    let tool_results = session
        .rich_history
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| matches!(block, crate::api::ContentBlock::ToolResult(_)))
        .count();
    format!(
        "Rust context summary\nmessages: {} (user {}, assistant {}, system {})\nmessage characters: {}\nmessage text only, excludes tool results: {}\nrich messages: {}\nrich blocks: {}\ntool calls: {}\ntool results: {}\nworking directory: {}",
        session.messages.len(),
        user_messages,
        assistant_messages,
        system_messages,
        message_chars,
        message_text_tokens,
        session.rich_history.len(),
        rich_blocks,
        tool_calls,
        tool_results,
        session.metadata.cwd.as_deref().unwrap_or("(unknown)")
    )
}

/// The per-category panel the `context` subcommand prints after
/// [`context_text`].
///
/// The slash handler (`main.rs::handle_action`) already holds the live
/// registry and client; this standalone path has neither, so it measures what
/// the session record and workspace can supply: the rich history, the built-in
/// tool definitions, the workspace memory files, the active agent roster and
/// the discovered skills. The API counter is injected only when a credential is
/// configured; `None` is legacy's both-paths-null behaviour, and the renderer's
/// `> 0` gate then hides every API-backed category instead of fabricating it.
pub fn context_panel_for_session(session: &crate::session::Session, options: &Options) -> String {
    let settings = crate::config::Settings::load(options).ok();
    let model = options
        .model
        .clone()
        .or_else(|| settings.as_ref().map(|settings| settings.model.clone()))
        .unwrap_or_else(|| "unknown".to_owned());
    let client = settings
        .filter(|settings| !settings.api_key.trim().is_empty())
        .and_then(|settings| crate::api::ApiClient::new(settings).ok());
    // A standalone `context` invocation builds its own client, so the cached
    // deployment window has to be registered here too; otherwise a gateway
    // model reads the 200k fallback even though a 1M row is cached on disk.
    if let Some(client) = client.as_ref() {
        client.warm_deployment_limits(&model);
    }
    let counter = |request: &crate::context_breakdown::ApiCountRequest| -> Option<i64> {
        client
            .as_ref()
            .and_then(|client| {
                client.count_messages_tokens_with_api(&request.messages, &request.tools)
            })
            .map(|tokens| tokens as i64)
    };
    let api_count = client
        .as_ref()
        .map(|_| &counter as &dyn Fn(&crate::context_breakdown::ApiCountRequest) -> Option<i64>);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    context_panel_for_session_with_counter(session, options, &model, &cwd, api_count)
}

/// [`context_panel_for_session`] with the counter injected, so the wiring —
/// every category row and its percentage — is testable without a socket.
pub(crate) fn context_panel_for_session_with_counter(
    session: &crate::session::Session,
    options: &Options,
    model: &str,
    cwd: &std::path::Path,
    api_count: Option<&dyn Fn(&crate::context_breakdown::ApiCountRequest) -> Option<i64>>,
) -> String {
    let history = &session.rich_history;
    let tools = crate::tools::definitions_for_tools()
        .into_iter()
        .map(|tool| {
            crate::context_breakdown::BreakdownTool::new(
                &tool.name,
                crate::mcp::is_mcp_tool_name(&tool.name),
                &tool.description,
                tool.input_schema,
            )
        })
        .collect();
    // `filterInjectedMemoryFiles(await getMemoryFiles())` (`:329`): the same
    // workspace walk a fresh session performs. The session record does not
    // persist file contents, so this is the one input the standalone command
    // must reload rather than reuse.
    let memory_files = crate::context::ConversationContext::load(options, false, &|| false)
        .map(|context| {
            context
                .files
                .iter()
                .filter(|file| file.globs.is_none())
                .map(|file| crate::context_breakdown::BreakdownMemoryFile {
                    path: file.path.to_string_lossy().into_owned(),
                    file_type: file.kind.as_str().to_owned(),
                    content: file.content.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let roster =
        crate::agents::load_agents_with_plugins(&crate::agents::default_setting_sources(), &[]).all;
    let agents_input = crate::agents::active_agents(&roster)
        .iter()
        .map(crate::context_breakdown::agent_breakdown_input)
        .collect();
    let skills = crate::context_breakdown::skill_breakdown_inputs(crate::skills::discover_tagged(
        &crate::skills::skill_roots_tagged(cwd),
    ));
    let context_window = crate::compact::model_context_window(model);
    let window_override = std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|raw| crate::compact::js_parse_int_radix10(&raw));
    let percent_override = std::env::var("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").ok();
    let auto_compact_enabled = crate::compact::is_auto_compact_enabled_for_process();
    let auto_compact_threshold = if auto_compact_enabled {
        Some(crate::compact::auto_compact_threshold(
            context_window,
            crate::compact::model_max_output_tokens(model),
            window_override,
            percent_override.as_deref(),
        ))
    } else {
        None
    };
    let inputs = crate::context_breakdown::BreakdownInputs {
        // The generated system prompt and gitStatus are not persisted in the
        // session record. The slash path measures them; this one leaves the
        // category absent rather than inventing a prompt it never saw.
        system_prompt_parts: Vec::new(),
        memory_files,
        tools,
        agents: agents_input,
        messages: crate::context_breakdown::messages_from_rich(history),
        context_window,
        auto_compact_enabled,
        auto_compact_threshold,
        skip_reserved_buffer: false,
        tool_search_defers_builtin: false,
        tool_search_defers_mcp: false,
        deferred_builtin_tool_names: Vec::new(),
        loaded_tool_names: crate::context_breakdown::loaded_tool_names_from_rich(history),
        skills,
        total_commands: 0,
        included_commands: 0,
        user_type_ant: std::env::var("USER_TYPE").as_deref() == Ok("ant"),
        claude_code_simple: options.bare || crate::config::env_truthy("CLAUDE_CODE_SIMPLE"),
        api_usage: None,
        model: model.to_owned(),
        terminal_width: crossterm::terminal::size().ok().map(|(w, _)| w as i64),
        boundary_marker: crate::context_breakdown::SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
        api_count,
    };
    crate::context_breakdown_render(&crate::context_breakdown::analyze_context(&inputs))
}

/// `path.relative(getCwd(), file)` from legacy's `/files`
/// (`src/commands/files/files.ts:17`).
///
/// Node's `relative` resolves both arguments, compares their roots
/// case-insensitively on Windows (a target on another drive or UNC share is
/// returned absolute), and preserves the target's own spelling in the result.
/// The cache keys are already `path.normalize`d, so only the drive/root
/// comparison and the component diff are left to do.
fn files_display_path(cwd: &std::path::Path, file: &std::path::Path) -> String {
    if !file.is_absolute() {
        // `relative` resolves a relative `to` against the process cwd, which
        // is the same `cwd` passed to `from` here; the key resolves to itself.
        return file.to_string_lossy().into_owned();
    }
    if !cwd.is_absolute() {
        // Without an absolute cwd there is nothing to diff against; showing
        // the absolute target is the same fallback Node uses for other roots.
        return file.to_string_lossy().into_owned();
    }
    let is_windows = cfg!(windows);
    let sep = if is_windows { '\\' } else { '/' };
    let prefix = |path: &std::path::Path| -> Option<String> {
        path.components().find_map(|component| match component {
            std::path::Component::Prefix(prefix) => {
                let text = prefix.as_os_str().to_string_lossy();
                Some(if is_windows {
                    text.to_ascii_lowercase()
                } else {
                    text.into_owned()
                })
            }
            _ => None,
        })
    };
    if prefix(cwd) != prefix(file) {
        return file.to_string_lossy().into_owned();
    }
    let normals = |path: &std::path::Path| -> Vec<String> {
        path.components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    };
    let from = normals(cwd);
    let to = normals(file);
    let same = |a: &String, b: &String| {
        if is_windows {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| same(a, b))
        .count();
    let mut parts: Vec<String> =
        std::iter::repeat_n("..".to_owned(), from.len() - common).collect();
    parts.extend(to[common..].iter().cloned());
    parts.join(&sep.to_string())
}

/// List the files the model has been shown in this session.
///
/// Legacy's `/files` prints `cacheKeys(context.readFileState)` relative to
/// `getCwd()` (`src/commands/files/files.ts:11`, `:17`). Rust's equivalent is
/// the registry's live `FileStateCache`: it is written through `Workspace` by
/// Read/Edit/Write and NotebookEdit, and directly by the memory attachment
/// producers. History is not a substitute — it cannot see a writer that emits
/// no tool call (memory injection), and it keeps every file the LRU has since
/// evicted.
pub fn files_text(
    read_file_state: &crate::attachments::FileStateCache,
    cwd: &std::path::Path,
) -> String {
    // Legacy gates the whole command on `isEnabled: () => process.env.USER_TYPE
    // === 'ant'` (`src/commands/files/index.ts:7`). A command whose `isEnabled`
    // is false is not registered, so a headless `/files` is answered by the
    // unknown-command path with exactly this text — it lists nothing and, in
    // particular, does not reveal the context cache to an external build.
    let user_type_ant = std::env::var("USER_TYPE").as_deref() == Ok("ant");
    files_text_for(read_file_state, cwd, user_type_ant)
}

/// [`files_text`] with the `USER_TYPE === 'ant'` gate injected, so both arms
/// are testable without writing the shared process environment.
pub(crate) fn files_text_for(
    read_file_state: &crate::attachments::FileStateCache,
    cwd: &std::path::Path,
    user_type_ant: bool,
) -> String {
    if !user_type_ant {
        return "Unknown skill: files".into();
    }
    let files: Vec<String> = read_file_state
        .keys()
        .into_iter()
        .map(|file| files_display_path(cwd, std::path::Path::new(&file)))
        .collect();
    if files.is_empty() {
        "No files in context".into()
    } else {
        format!("Files in context:\n{}", files.join("\n"))
    }
}

/// List memory/instruction files visible to the current Rust project.
///
/// Discovery is intentionally read-only. The legacy command opens an editor
/// after an interactive picker; Rust reports real paths and leaves editing to
/// a future editor integration instead of claiming a write occurred.
pub fn memory_text(project: &std::path::Path) -> String {
    let home = crate::config::home_dir();
    let mut candidates = Vec::new();
    if let Some(home) = home.as_deref() {
        candidates.extend([
            home.join(".codeness/CLAUDE.md"),
            home.join(".codeness/CLAUDE.local.md"),
            home.join(".claude/CLAUDE.md"),
            home.join(".claude/CLAUDE.local.md"),
        ]);
    }

    let mut current = Some(project);
    while let Some(directory) = current {
        for relative in [
            "CLAUDE.md",
            "CLAUDE.local.md",
            ".claude/CLAUDE.md",
            ".claude/CLAUDE.local.md",
            ".codeness/CLAUDE.md",
            ".codeness/CLAUDE.local.md",
        ] {
            candidates.push(directory.join(relative));
        }
        for rules in [
            directory.join(".claude/rules"),
            directory.join(".codeness/rules"),
        ] {
            if let Ok(entries) = std::fs::read_dir(rules) {
                candidates.extend(entries.flatten().map(|entry| entry.path()).filter(|path| {
                    path.is_file()
                        && path
                            .extension()
                            .and_then(|value| value.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
                }));
            }
        }
        current = directory.parent();
    }

    let mut paths = std::collections::BTreeMap::new();
    for path in candidates {
        if !path.is_file() {
            continue;
        }
        let normalized = path.canonicalize().unwrap_or(path);
        paths.insert(
            normalized.to_string_lossy().to_ascii_lowercase(),
            normalized,
        );
    }
    if paths.is_empty() {
        return "No memory files found.".into();
    }

    let mut lines = vec!["Memory files:".to_owned()];
    for path in paths.into_values() {
        // Windows canonicalization prefixes drive paths with `\\?\`; the
        // picker's relative label must use the ordinary spelling so a project
        // file renders as `CLAUDE.md`, not a verbatim absolute path.
        let display_path = path
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .map(std::path::PathBuf::from)
            .unwrap_or(path);
        let display = display_path
            .strip_prefix(project)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .map(|relative| relative.display().to_string())
            .unwrap_or_else(|| display_path.display().to_string());
        lines.push(format!("  {display}"));
    }
    lines.join("\n")
}

/// Summarize local hook configuration without executing hooks or echoing
/// arguments that may contain credentials. Interactive editing remains
/// outside the Rust text CLI.
pub fn hooks_text(project: &std::path::Path) -> Result<String> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CODENESS_HOOKS_CONFIG") {
        candidates.push(std::path::PathBuf::from(path));
    }
    candidates.push(project.join(".codeness/hooks.json"));
    candidates.push(project.join(".claude/hooks.json"));
    if let Some(config_dir) = std::env::var_os("CODENESS_CONFIG_DIR") {
        candidates.push(std::path::PathBuf::from(config_dir).join("hooks.json"));
    }

    for path in candidates {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            continue;
        }
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("invalid hook config {}", path.display()))?;
        let Some(entries) = value.as_object() else {
            bail!("hook config {} must be a JSON object", path.display());
        };
        let mut lines = vec![format!("Hooks ({})", path.display())];
        for (event, entry) in entries {
            let command = entry
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("<unsupported>");
            let args = entry
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            lines.push(format!("  {event}: {command} ({args} args)"));
        }
        return Ok(lines.join("\n"));
    }
    Ok("No hook configuration found.".into())
}

/// Return a read-only text view of the current Git working-tree changes for
/// non-interactive output. The TUI mounts `tty::diff_dialog` instead.
pub fn git_diff_text(cwd: &std::path::Path) -> Result<String> {
    let inside = run_git(cwd, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.trim() != "true" {
        bail!("/diff requires a Git working tree");
    }
    let status = run_git(cwd, &["status", "--short", "--untracked-files=normal"])?;
    let diff = match run_git(
        cwd,
        &[
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--binary",
            "HEAD",
            "--",
        ],
    ) {
        Ok(diff) => diff,
        Err(_) => run_git(
            cwd,
            &["diff", "--no-ext-diff", "--no-color", "--binary", "--"],
        )?,
    };
    if status.trim().is_empty() && diff.trim().is_empty() {
        return Ok("Working tree clean.".into());
    }
    let mut output = String::from("Working tree changes:\n");
    if !status.trim().is_empty() {
        output.push_str("Status:\n");
        output.push_str(status.trim_end());
        output.push('\n');
    }
    if !diff.trim().is_empty() {
        output.push_str("\nDiff:\n");
        output.push_str(diff.trim_end());
    } else if !status.trim().is_empty() {
        output.push_str("\nNo tracked diff; status includes untracked or staged-only paths.\n");
    }
    Ok(output)
}

fn run_git(cwd: &std::path::Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_PAGER", "cat")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .with_context(|| format!("git diff unavailable: could not execute git"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        bail!(
            "git command failed ({}): {}",
            output.status,
            if error.is_empty() {
                "unknown git error"
            } else {
                &error
            }
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn permissions_command(
    args: &GenericArgs,
    shutdown: &crate::lifecycle::ShutdownController,
) -> Result<()> {
    // The tokens after the verb are legacy's slash-command argument slot
    // (`/permissions [args]`); this report takes none, so refuse extras as the
    // previous revision did rather than silently ignoring them.
    if !args.args.is_empty() {
        bail!("usage: codeness permissions");
    }
    let options = effective_policy_options()?;
    let plugin_dirs = crate::plugins::active_plugin_dirs(&options)?;
    // THE registry constructor `run()` uses (`main.rs:414`), not a re-derivation
    // of it. `tool_permissions` reads exactly two things from it — the advertised
    // tool universe (`registry.definitions`, which also decides whether a
    // `--allowed-tools mcp__server__tool` rule passes `validate_rule`) and the
    // `--tools` deny expansion (`registry.base_tools_denied`) — and both of those
    // are only trustworthy if they are produced the same way the session produces
    // them. Building a narrower table here would be the second-definition failure
    // mode this fix exists to remove, and it would understate the report.
    // This verb never runs the workspace trust dialog, so a project/local
    // `headersHelper` must not execute: the registry is opened only to build
    // the tool universe this report reads.
    let registry = crate::ToolRegistry::open(
        &options,
        shutdown,
        &plugin_dirs,
        crate::mcp::HeadersHelperContext::untrusted(),
        None,
    )?;
    let settings = effective_policy_settings(&options)?;
    let mode = crate::resolve_permission_mode(&options, &settings, false)?;
    // One call, the same one the session's `permissions` value is built from
    // (`main.rs:426`), which is the value `main.rs:2169` prints for `/permissions`.
    // Reusing it is the point of this fix: there is now ONE function that turns
    // settings + flags into a policy, and this command cannot report something
    // enforcement disagrees with.
    let permissions = crate::tool_permissions(&options, &registry, mode.mode, &[])?;
    // `summary()` alone cannot express a settings rule — see
    // `Permissions::effective_report` for the proof from `decide_rule`'s step
    // order — so both are printed: the shape, then the per-tool outcome the
    // shape is blind to.
    //
    // DIVERGENCE, stated because it is the one place the two permission reports
    // are no longer the same bytes: the interactive `/permissions` at
    // `main.rs:2169` prints `permissions.summary()` on the SAME object and so
    // still omits the per-tool block. The policy behind both is now identical;
    // the rendering is not. Closing that means editing `main.rs`, which no lane
    // owns this wave — the two-line hunk is in `.lane/main-rs.hunk.txt`, NOT
    // applied.
    println!("{}", permissions.summary());
    println!("{}", permissions.effective_report());
    Ok(())
}

/// The parsed invocation for the read-only status verbs that `run()` dispatches
/// *before* it builds its own `Options`-derived state.
///
/// `dispatch_command` is reached at `main.rs:268`, which `return`s out of `run()`
/// ahead of `resolve_permission_mode` (`:405`), `ToolRegistry::open` (`:414`) and
/// `tool_permissions` (`:426`), so those values do not exist on this path and
/// cannot be threaded in without editing `main.rs` (owned by no lane). This
/// re-derives the FIRST one instead — the same three steps `run()` applies to
/// argv, in the same order:
///
///   1. `std::env::args()` (`main.rs:157`),
///   2. `bootstrap::apply_rewrites` (`main.rs:204`) — the two pre-parse token
///      rewrites (`--update`/`--upgrade` at `bootstrap.rs:330`, `-d2e` at `:341`),
///   3. `Options::try_parse_from` (`main.rs:205`).
///
/// Faithful because nothing between the parse and the dispatch mutates `options`:
/// `validation::validate` (`:216`), the `--setting-sources` arm (`:220`) and
/// `apply_safe_settings_env` (`:260`) all take it by shared reference, and the
/// `mut` on `main.rs:205` is first used at `:1893` (`options.effort = …`), on the
/// session path this call site cannot reach. Re-parse is the in-tree answer
/// already used for a `&Options` on a pre-dispatch path —
/// `provider_command_with_options` (`main.rs:263`) is handed one precisely
/// because `run()` still owns it there; this verb was not given the same
/// treatment, and `commands::provider_command` reaches its argv the same way.
fn effective_policy_options() -> Result<Options> {
    let mut argv: Vec<String> = std::env::args().collect();
    crate::bootstrap::apply_rewrites(&mut argv);
    Options::try_parse_from(argv).context("could not re-read the command line")
}

/// The merged settings document `run()` feeds to the mode resolver.
///
/// Same load, same three inputs, in the same order as `main.rs:383-390`: the
/// `--settings`-aware paths, the process-wide enabled-source selection (set at
/// `main.rs:222`, BEFORE the `:268` dispatch that reaches this command, so
/// `--setting-sources ''` is honoured here exactly as it is in a session), and
/// the local policy sources.
///
/// The refusals that load collected are reported on stderr before the document
/// is returned, because this call site is the one that used to be a silent
/// discard: it took `.settings` and dropped `.errors`, and `.settings` is by
/// construction missing every document that failed validation — so a live
/// `"deny"` rule sitting next to an unrelated typo reached this command having
/// simply vanished. `config::report_settings_errors` carries the reasoning and
/// the legacy lines that authorise the notice; the merge itself is unchanged.
fn effective_policy_settings(options: &Options) -> Result<serde_json::Value> {
    let paths = config::SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
    let loaded = config::load_settings_with_errors(
        &paths,
        &config::enabled_setting_sources(),
        &config::local_policy_sources(&paths),
        None,
    );
    config::report_settings_errors(&loaded);
    Ok(loaded.settings)
}

pub fn history_text(session: &crate::session::Session, query: &str) -> String {
    let query = query.trim().to_ascii_lowercase();
    let mut lines = Vec::new();
    for (index, message) in session
        .messages
        .iter()
        .filter(|message| message.role == "user")
        .rev()
        .enumerate()
    {
        let text = message.content.trim();
        if text.is_empty() || (!query.is_empty() && !text.to_ascii_lowercase().contains(&query)) {
            continue;
        }
        let preview = text.lines().next().unwrap_or_default();
        lines.push(format!("{}: {}", index + 1, preview));
        if lines.len() == 50 {
            break;
        }
    }
    if lines.is_empty() {
        "No matching prompts.".into()
    } else {
        lines.join("\n")
    }
}

fn history_command(args: &GenericArgs) -> Result<()> {
    let query = args.args.join(" ");
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let session = crate::session::SessionLocator::new(paths.data_dir)?
        .latest_for_cwd(&std::env::current_dir()?)?
        .context("no Rust-native session found in this working directory")?;
    println!("{}", history_text(&session, &query));
    Ok(())
}

pub fn normalize_effort(value: &str) -> Result<Option<String>> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(None),
        "none" | "low" | "medium" | "high" | "xhigh" | "max" => {
            Ok(Some(value.trim().to_ascii_lowercase()))
        }
        other => bail!("effort must be none, low, medium, high, xhigh, max, or auto (got {other})"),
    }
}

fn effort_command(args: &GenericArgs) -> Result<()> {
    match args.args.as_slice() {
        [] => println!(
            "Use `--effort none|low|medium|high|xhigh|max|auto` for a request, or `/effort LEVEL` in an interactive session."
        ),
        [value] => {
            let normalized = normalize_effort(value)?;
            println!(
                "Effort override: {}",
                normalized.as_deref().unwrap_or("auto")
            );
        }
        _ => bail!("usage: codeness effort [none|low|medium|high|xhigh|max|auto]"),
    }
    Ok(())
}

fn context_command(args: &GenericArgs, options: &Options) -> Result<()> {
    if !args.args.is_empty() {
        bail!("usage: codeness context");
    }
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let session = crate::session::SessionLocator::new(paths.data_dir)?
        .latest_for_cwd(&std::env::current_dir()?)?
        .context("no Rust-native session found in this working directory")?;
    println!("{}", context_text(&session));
    println!("{}", context_panel_for_session(&session, options));
    Ok(())
}

fn skills_command(args: &GenericArgs) -> Result<()> {
    // DELIBERATE, RECORDED DIVERGENCE — not fixed to parity.
    //
    // Legacy has no `skills` subcommand at all: `codeness-legacy skills` is a
    // POSITIONAL PROMPT (measured — it starts a session whose prompt is the word
    // "skills"), and `skills --help` therefore prints the TOP-LEVEL help on
    // stdout at rc 0 (8491 bytes; `.loop/audit-2026-10-24/cli-parity.md`). This
    // CLI instead ships a read-only skills panel as its own subcommand, one of
    // ~26 Rust-only verbs. Strict parity would DELETE shipped functionality
    // that users may already use, which the standing brief weighs heavier than
    // argv-shape divergence; the direction here is additive (Rust accepts what
    // legacy accepts *plus* these verbs), and it is now disclosed in
    // COMPATIBILITY.md rather than left as a silent superset.
    //
    // What WAS fixed: `--help`/`-h`/`help` used to fall into the "unexpected
    // argument" bail below or clap's generic `[ARGS]...` stub. A help flag on an
    // extension must describe the extension.
    if args
        .args
        .first()
        .is_some_and(|flag| matches!(flag.as_str(), "--help" | "-h" | "help"))
    {
        println!(
            "Usage: codeness skills

List discovered skills with their settings source and loader provenance.

Rust extension: legacy Claude Code has no `skills` subcommand (bare `skills` is
treated as a prompt) and the interactive menu is `/skills`.
"
        );
        return Ok(());
    }
    if !args.args.is_empty() {
        bail!("usage: codeness skills");
    }
    // The legacy `/skills` menu (`src/components/skills/SkillsMenu.tsx`) is a
    // provenance view: it filters on `loadedFrom` and groups on `source`, and
    // neither claim exists on the plain command catalog. This surface renders
    // the panel from the same tagged discovery roots the loaders assert, so
    // each row states which settings layer owns the skill and which loader arm
    // admitted it. The slash `/skills` path stays on the catalog listing until
    // the interactive surface owns the menu.
    let project = std::env::current_dir()?;
    println!("{}", crate::skills::skill_panel_for(&project, &[]));
    Ok(())
}

/// Compact help keeps the legacy command list. Native model and effort wording
/// is pinned in `tests/golden/differential/known_divergences.tsv`.
pub fn top_level_help() -> String {
    include_str!("prompts/top_level_help.txt").replace("\r\n", "\n")
}

/// Print mode has the same options but no commands section or command operand.
pub fn top_level_print_help() -> String {
    include_str!("prompts/top_level_print_help.txt").replace("\r\n", "\n")
}

/// Legacy's `--help`/`-h` bytes for the five clap-stub verbs, the M4 item in
/// `.loop/r55-survey/CLI-SURFACE.md`.
///
/// The bytes are legacy's own, captured this lane by running the legacy CLI's
/// commander (`bun run ./src/bootstrap-entry.ts <verb> --help` from a checkout
/// with installed dependencies, rc 0, stdout only) and reproduced here with the
/// one token legacy's `Usage:` line cannot share with this CLI: legacy's program
/// name is `codeness-legacy` (`src/main.tsx:974`), this CLI's is `codeness`, so
/// every block is legacy's bytes minus 7 bytes of that substitution — the same
/// delta and the same reasoning the `mcp`/`auth` goldens record
/// (`rust/commands.rs` `mcp_command`, `tests/cli_fixture.rs` `AUTH_*_HELP`).
/// The captures themselves (pre-substitution, byte counts 263/296/262/166/140)
/// are provenance-checked by the fixture's size assertions in
/// `tests/cli_fixture.rs`, and the capture method was validated by reproducing
/// `.tmp-cli-parity-audit/ts-auth-help.txt` (338 bytes) with it, byte-identical,
/// before anything was captured.
///
/// Only `--help` and `-h` count as a help request — measured against legacy, not
/// assumed:
/// * `agents --help`, `doctor --help`, `install --help`, `setup-token --help`,
///   `update --help` → these bytes on stdout, rc 0.
/// * `agents extra --help`, `install 1.2.3 --help`, `install --help extra` →
///   ALSO these bytes (commander's `outputHelpIfRequested` scans the option list
///   before the action runs, so position after the verb does not matter).
///   `doctor --help extra` behaves the same way and is answered by
///   `doctor_command`'s own parse (round 83) rather than here; the two agree on
///   the bytes, which `tests/doctor_lane_r83.rs` pins from both sides.
/// * `agents help` (the bare word) → NOT help: `error: too many arguments for
///   'agents'. Expected 0 arguments but got 1.`, rc 1. Legacy's commander adds
///   the `help` subcommand only under commands that declare subcommands, and
///   none of these five does, so the word is a positional here. The handlers'
///   existing refusal of the word is left untouched.
///
/// Two accepted divergences, both in obscure argv shapes, both measured (not
/// assumed) against `src/main.tsx`; neither is asserted as parity below:
/// * `agents --setting-sources bogus --help`: legacy parses options (running the
///   `--setting-sources` argParser) before printing help, so it exits 1 with
///   `Error processing --setting-sources: Invalid setting source: bogus...`.
///   This path prints the help block at rc 0. Reproducing the validation-first
///   order needs `rust/agents.rs`/`rust/config.rs`, which this lane does not own;
///   the common shapes (`--help` alone, or with a VALID source) agree on both.
/// * `agents -- --help`: legacy treats the post-`--` `--help` as a positional and
///   errors (rc 1); clap consumes the `--` before the handler sees it, so this
///   path prints help. Any `--`-aware guard would be dead here, because clap
///   strips the separator before `dispatch_command` ever sees it.
///
/// The scan skips the token AFTER `--setting-sources`, because that option takes
/// a value and commander feeds the value to its argParser rather than reading it
/// as a flag: `agents --setting-sources --help` makes legacy exit 1 with
/// `Invalid setting source: --help`, and `--setting-sources=-h` likewise errors
/// on the literal `-h` (both measured). `--setting-sources` is the only
/// value-taking option among these five verbs — `install --force` is the other
/// boolean — so the skip has no other effect, and the
/// `=` spelling is a single token that the exact-match test never reads as a
/// help request in the first place.
pub fn subcommand_help_text(name: &str, args: &GenericArgs) -> Option<&'static str> {
    // Visible to `rust/main.rs` as well: `provider`/`compact` are intercepted
    // before `dispatch_command` there, so their `-h`/`--help` routing lives in
    // `main.rs` but the bytes stay here, next to every other verb's block.
    let text = match name {
        "agents" => AGENTS_HELP,
        // `doctor` is deliberately ABSENT: since round 83 `doctor_command` ports
        // commander's full grammar for that verb, help included, and it is the
        // only place that can see the difference between `doctor --help` (help)
        // and `doctor -- --help` (one excess argument). Doctoring it here would
        // answer the second shape with help — measured wrong against commander,
        // because clap strips the separator before this scan ever runs. The bytes
        // are the same `DOCTOR_HELP` either way, so nothing about the help output
        // changed.
        "install" => INSTALL_HELP,
        "setup-token" => SETUP_TOKEN_HELP,
        // `upgrade` is clap's alias on this same variant, so dispatch reports
        // the variant's name and the alias inherits these bytes; the fixture
        // asserts `upgrade --help` equals `update --help`.
        "update" => UPDATE_HELP,
        // Nine Rust-only verbs. These are NOT legacy bytes: legacy has no
        // top-level subcommand for any of them (`codeness-legacy <verb> --help`
        // answers its unknown-command fallback — 8491 B of TOP-LEVEL help,
        // identical for all nine and for a control verb that exists nowhere;
        // `.loop/r55c-verbs/MANIFEST.txt`). So the text below is written to
        // describe this CLI's own behaviour, and each block says so in its last
        // line, following `skills_command` (`:3987-3995`), which established that
        // shape. Nothing here claims parity with legacy, and the `-h, --help` row
        // is deliberately absent because clap's auto-added row is gone the moment
        // `disable_help_flag` is set — printing it would advertise a flag the
        // renderer, not clap, now owns.
        "status" => STATUS_HELP,
        "context" => CONTEXT_HELP,
        "permissions" => PERMISSIONS_HELP,
        "effort" => EFFORT_HELP,
        "add-model" => ADD_MODEL_HELP,
        "remove-model" => REMOVE_MODEL_HELP,
        "config" => CONFIG_HELP,
        "session" => SESSION_HELP,
        "worktree" => WORKTREE_HELP,
        // Ten legacy-NAMED verbs that the legacy build used for parity does not
        // register: measured 2026-11-04, `codeness-legacy <verb> --help` answers
        // the 8491-byte TOP-LEVEL help for each of these and for a control verb
        // (`zzz-not-a-verb`). So, exactly like the nine extension verbs above,
        // there are no legacy bytes to be equal to; each block below describes
        // the Rust implementation and says in its last line what legacy's
        // runnable build does instead. `up` is the dispatch name for the
        // `rollback` alias, so both spellings reach `UP_HELP`.
        "server" => SERVER_HELP,
        "ssh" => SSH_HELP,
        "open" => OPEN_HELP,
        "auto-mode" => AUTO_MODE_HELP,
        "up" => UP_HELP,
        "log" => LOG_HELP,
        "error" => ERROR_HELP,
        "export" => EXPORT_HELP,
        "task" => TASK_HELP,
        "completion" => COMPLETION_HELP,
        "provider" => PROVIDER_HELP,
        "compact" => COMPACT_HELP,
        // `remote`/`sync`/`bridge` are not legacy subcommands either (legacy
        // knows `remote` only as the `[session]` slash alias,
        // `src/commands/session/index.ts:7`, so the legacy binary answers
        // their `--help` with the 8491-byte top-level help); the text below
        // is this CLI's own Remote Control usage, byte-identical in content
        // to what the bootstrap fast path renders via
        // `bridge_main::help_text` (`KAIROS_FEATURE_ON` is false and
        // `show_server` is false on the dispatch call, so the gated sections
        // are absent). This arm is defence-in-depth: every `remote|sync|bridge`
        // argv today reaches `dispatch_remote_control` before
        // `dispatch_command`, but if that ever changes, `--help` must still
        // print help here rather than falling through to `remote_control_command`
        // and attempting live registration.
        "remote" | "sync" | "bridge" => REMOTE_HELP,
        _ => return None,
    };
    let mut tokens = args.args.iter();
    while let Some(token) = tokens.next() {
        match token.as_str() {
            "--help" | "-h" => return Some(text),
            // The next token is this option's value, never a flag.
            "--setting-sources" => {
                tokens.next();
            }
            _ => {}
        }
    }
    None
}

const AGENTS_HELP: &str = "Usage: codeness agents [options]

List configured agents

Options:
  -h, --help                   Display help for command
  --setting-sources <sources>  Comma-separated list of setting sources to load
                               (user, project, local).
";

const DOCTOR_HELP: &str = "Usage: codeness doctor [options]

Check the health of your Claude Code auto-updater. Note: The workspace trust
dialog is skipped and stdio servers from .mcp.json are spawned for health
checks. Only use this command in directories you trust.

Options:
  -h, --help  Display help for command
";

const INSTALL_HELP: &str = "Usage: codeness install [options] [target]

Install Claude Code native build. Use [target] to specify version (stable,
latest, or specific version)

Options:
  --force     Force installation even if already installed
  -h, --help  Display help for command
";

const SETUP_TOKEN_HELP: &str = "Usage: codeness setup-token [options]

Set up a long-lived authentication token (requires Claude subscription)

Options:
  -h, --help  Display help for command
";

const UPDATE_HELP: &str = "Usage: codeness update|upgrade [options]

Check for updates and install if available

Options:
  -h, --help  Display help for command
";

// The nine blocks below are NOT legacy captures. Each describes this CLI's own
// behaviour, taken from the handler it names, and each says in its last line that
// there is no legacy subcommand behind it. `worktree` is the only one of the nine
// with no legacy presence at any layer; the other eight exist in legacy as
// INTERACTIVE slash commands (`src/commands.ts:261-339`, files under
// `src/commands/<name>/`), which is a different surface from a subcommand.
//
// The `Options:` block lists `-h, --help` because the renderer here, not clap, now
// answers both spellings — `subcommand_help_text` scans args for exactly those two
// tokens. The bare word `help` is deliberately absent: for these verbs it is a
// positional, and the handlers refuse it (`status extra` → `usage: codeness status`
// at rc 1, measured), which is what the fixture pins.

const STATUS_HELP: &str = "Usage: codeness status

Report the CLI version, working directory, the most recent Rust-native session for
this directory, and the current provider (rust/commands.rs::status_command).

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `status`
subcommand, only the interactive `/status` command (src/commands/status/index.ts).
";

const CONTEXT_HELP: &str = "Usage: codeness context

Print a token-and-message breakdown and the per-category context-window panel for
the most recent Rust-native session for this working directory
(rust/commands.rs::context_command). Requires that a session exists for the
current directory; it errors if none does.

Category token totals come from the provider's count-tokens endpoint when a
credential is configured. Without one they stay at legacy's zero (the same
both-paths-null behaviour as `/context` when the API cannot answer), and the
renderer hides those rows.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `context`
subcommand, only the interactive `/context` command (src/commands/context/index.ts).
";

const PERMISSIONS_HELP: &str = "Usage: codeness permissions

Print the permission policy this invocation would resolve: first its SHAPE with
counts (the read/write/process baselines, plan mode, the dont-ask state, and how many
known tools, allowed rules, grant rules, ask rules, denied rules, plan denials and
overrides are in force), then the decision each tool name actually reaches. Both come
from the same resolver the session uses, so a `permissions.deny` rule in
`.claude/settings.json` shows up as `Read: deny`.

Two limits, both inherited from the resolver rather than added here: the shape's
`read`/`write`/`process` lines are category baselines, so a name-scoped rule moves
`Read: deny` and not `read: deny` -- read the second block for what a rule does; and
`permissions.defaultMode` is not applied by the resolver at all (recorded in
rust/main.rs, `initialPermissionModeFromCLI` step 3), so a settings-chosen mode does
not appear in either block. `--permission-mode`, `--tools`, `--allowed-tools` and
`--disallowed-tools` cannot be combined with any subcommand, so they never reach this
report; `--settings`, `--setting-sources` and `--dangerously-skip-permissions` can,
and do.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no
`permissions` subcommand, only the interactive `/permissions` command
(src/commands/permissions/index.ts).
";

const EFFORT_HELP: &str = "Usage: codeness effort [none|low|medium|high|xhigh|max|auto]

With no argument, explain how to set effort. With one, echo the normalised effort
override (rust/commands.rs::effort_command). This only reports the override; to
apply it for a real request use `--effort LEVEL` on the top-level command, or
`/effort LEVEL` in an interactive session.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `effort`
subcommand, only the interactive `/effort` command (src/commands/effort/index.ts).
";

const ADD_MODEL_HELP: &str = "Usage: codeness add-model [PROVIDER_INDEX] <MODEL_ID>

Append MODEL_ID to the saved-model list of a configured provider
(rust/commands.rs::provider_model_command). PROVIDER_INDEX is 1-based, a leading `#`
is accepted, and a provider id works in the same slot; omitted, the current provider
is used and with no current provider the first one. A multi-word MODEL_ID is joined
with spaces. Adding a model the provider already lists succeeds without duplicating
it, and writes the Rust config file.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `add-model`
subcommand, only the interactive `/add-model` command
(src/commands/add-model/index.ts).
";

const REMOVE_MODEL_HELP: &str = "Usage: codeness remove-model [PROVIDER_INDEX] <MODEL_ID>

Remove MODEL_ID from the saved-model list of a configured provider
(rust/commands.rs::provider_model_command). PROVIDER_INDEX is 1-based, a leading `#`
is accepted, and a provider id works in the same slot; omitted, the current provider
is used and with no current provider the first one. A multi-word MODEL_ID is joined
with spaces. Errors with `saved model not found: MODEL_ID` if the provider does not
list it, and writes the Rust config file.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no
`remove-model` subcommand, only the interactive `/remove-model` command
(src/commands/remove-model/index.ts).
";

const CONFIG_HELP: &str = "Usage: codeness config [show|path]

`show` (the default; `details` and `--show` are accepted spellings of it) prints the
resolved configuration directory, the config file path, whether that file exists,
and then a fixed allowlist of scalar keys (api_format, base_url, model, max_tokens,
current_provider_id) plus each provider's id and format
(rust/commands.rs::config_command, print_safe_config_values). `path` prints just the
file path. The directory honours CODENESS_CONFIG_DIR. There is no subcommand for
writing a setting — edit the JSON, or use the interactive `/config`.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `config`
subcommand, only the interactive `/config` command (src/commands/config/index.ts).
";

const SESSION_HELP: &str = "Usage: codeness session [VERB ...]

Inspect and edit persisted Rust-native sessions:
  list [--dir PATH] [--limit N] [--offset N]
  messages SESSION_ID [--limit N] [--offset N] [--include-system]
  search QUERY
  show SESSION_ID
  rename SESSION_ID NAME
  tag SESSION_ID TAG
  rewind SESSION_ID MESSAGE_COUNT
(rust/commands.rs::session_command). With no verb it prints that usage and exits 1.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `session`
subcommand, only the interactive `/session` command (src/commands/session/index.ts).
";

const WORKTREE_HELP: &str = "Usage: codeness worktree create NAME [REPOSITORY]
       codeness worktree remove PATH
       codeness worktree list
       codeness worktree status

Create or remove a git worktree for use as an isolated working directory
(rust/commands.rs::worktree_command). `create` takes the repository from
REPOSITORY, defaulting to the current directory, and prints the resulting path, branch
and whether it was newly created as JSON; `remove` always resolves the repository from
the current directory. `list` prints managed worktrees (branch and path), and `status`
prints the repository and worktree directory. Any other shape prints that usage and exits 1.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension with no legacy counterpart at all:
legacy Claude Code has neither a `worktree` subcommand nor a `/worktree` command.
";

// The ten blocks below are NOT legacy captures, for the same measured reason as
// the nine extension verbs above: the legacy build used for parity does not
// register any of these names, so `codeness-legacy <verb> --help` answers the
// 8491-byte top-level help (the same fallback a control verb gets). Each block
// describes this CLI's own implementation, taken from the handler it names, and
// each says in its last line what legacy's runnable build does instead. The
// `-h, --help` row is rendered by `subcommand_help_text`, not clap, because
// these variants carry `disable_help_flag` in `rust/cli_args.rs`.

const SERVER_HELP: &str = "Usage: codeness server create <URL> [--auth-token TOKEN] [--cwd PATH]
                               [--dangerously-skip-permissions]
       codeness server connect <WS_URL|cc+unix://SOCKET|SESSION_ID> <PROMPT>
                              [--auth-token TOKEN] [--dangerously-skip-permissions]
       codeness server list
       codeness server forget <SESSION_ID>

Manage direct-connect sessions against a codeness server (rust/commands.rs,
server_command). `create` POSTs to <URL>/sessions, requires an http(s) URL with
no embedded credentials and an existing --cwd directory (default: the current
directory), and records the returned session_id/ws_url in the local server
index, printing that record as JSON. `connect` opens the control plane for a
ws(s):// URL, a local cc+unix:// socket (Unix hosts only), or a session id from
the index, and sends PROMPT. `list` prints the index as JSON; `forget` removes
one session id. A bearer token comes from --auth-token, else
CLAUDE_CODE_OAUTH_TOKEN / ANTHROPIC_AUTH_TOKEN, else the config's oauth.json.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `server` -- `codeness-legacy server --help` answers the
top-level help (8491 bytes, measured). This text describes the Rust implementation.
";

const SSH_HELP: &str = "Usage: codeness ssh <HOST> [DIR] -p <PROMPT> [--model MODEL]
       [--resume VALUE] [--permission-mode MODE] [--continue|-c]
       [--dangerously-skip-permissions]

Run `codeness -p PROMPT` on HOST through the system ssh client
(rust/commands.rs, ssh_command), optionally after `cd DIR`. --model, --resume
and --permission-mode are forwarded to the remote codeness together with
--continue/-c and --dangerously-skip-permissions. HOST and DIR are validated
before the spawn: HOST may not contain whitespace, quotes, or control
characters, and DIR must be nonempty and NUL-free. Interactive ssh mode is not
migrated, so -p is required.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `ssh` -- `codeness-legacy ssh --help` answers the top-level
help (8491 bytes, measured). This text describes the Rust implementation.
";

const OPEN_HELP: &str = "Usage: codeness open <cc://|http(s)://|ws(s)://|cc+unix://...> -p <PROMPT>
       [--auth-token TOKEN] [--output-format text]
       [--dangerously-skip-permissions]

Open a direct-connect session and send PROMPT over its websocket control plane
(rust/commands.rs, open_command). An http(s):// or cc:// target first creates a
session and connects to the returned ws URL; ws(s):// connects directly;
cc+unix:// uses a local Unix socket (Unix hosts only). `cc://host` is rewritten
to https://host, and authToken/auth_token/token query parameters become the
bearer token. Only --output-format text is supported so far, and a -p prompt is
required; interactive mode is not migrated.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `open` -- `codeness-legacy open --help` answers the top-level
help (8491 bytes, measured). This text describes the Rust implementation.
";

const AUTO_MODE_HELP: &str =
    "Usage: codeness auto-mode <defaults|config|critique [--model <MODEL>]>

Inspect the auto-mode classifier rules (rust/auto_mode.rs).
  defaults  print the built-in default rule set as JSON.
  config    print the effective rules after merging the enabled settings sources
            (--setting-sources filters the layers).
  critique  requires the classifier provider; this build exits 5 with a message
            instead of reviewing the rules.

With no subcommand it prints this usage on stderr and exits 2, and so does an
unknown subcommand.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `auto-mode` -- `codeness-legacy auto-mode --help` answers the
top-level help (8491 bytes, measured). This text describes the Rust implementation.
";

const UP_HELP: &str = "Usage: codeness up

Reserved verb. The `up` (alias `rollback`) service is not implemented in this
build: invoking it exits 1 with `codeness: CodeNess up service is unavailable in
this build` (rust/commands.rs, service_notice).

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension placeholder: the legacy build used
for parity registers neither `up` nor `rollback` -- both --help spellings answer
the top-level help (8491 bytes, measured) -- and the Rust handler is a refusal,
so there are no legacy bytes to match.
";

const LOG_HELP: &str = "Usage: codeness log

Reserved verb. The `log` service is not implemented in this build: invoking it
exits 1 with `codeness: CodeNess log service is unavailable in this build`
(rust/commands.rs, service_notice).

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension placeholder: the legacy build used
for parity does not register `log` -- `codeness-legacy log --help` answers the
top-level help (8491 bytes, measured) -- and the Rust handler is a refusal, so
there are no legacy bytes to match.
";

const ERROR_HELP: &str = "Usage: codeness error

Reserved verb. The `error` service is not implemented in this build: invoking it
exits 1 with `codeness: CodeNess error service is unavailable in this build`
(rust/commands.rs, service_notice).

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension placeholder: the legacy build used
for parity does not register `error` -- `codeness-legacy error --help` answers the
top-level help (8491 bytes, measured) -- and the Rust handler is a refusal, so
there are no legacy bytes to match.
";

const EXPORT_HELP: &str = "Usage: codeness export [OUTPUT]
       codeness export SESSION_ID OUTPUT
       codeness export [--session SESSION_ID] [--output PATH | --stdout] [--json]

Render a Rust-native session as text and write it to a file, or print it with
--stdout (rust/commands.rs, export_command). With no SESSION_ID it uses the most
recent session for the current directory. The output path is confined to the
current directory: absolute paths and `..` components are refused. With --json,
a successful file write prints {session_id,path,bytes}; --stdout and --json
cannot be combined.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `export` -- `codeness-legacy export --help` answers the
top-level help (8491 bytes, measured). This text describes the Rust implementation.
";

const TASK_HELP: &str = "Usage: codeness task

Reserved verb. The `task` service is not implemented in this build: invoking it
exits 1 with `codeness: CodeNess task service is unavailable in this build`
(rust/commands.rs, service_notice).

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension placeholder: the legacy build used
for parity does not register `task` -- `codeness-legacy task --help` answers the
top-level help (8491 bytes, measured) -- and the Rust handler is a refusal, so
there are no legacy bytes to match.
";

const COMPLETION_HELP: &str = "Usage: codeness completion [bash|zsh|fish|powershell]

Print a shell completion script for the named shell (default: bash) covering
the commands and flags this build advertises (rust/commands.rs,
completion_command). More than one argument, or an unsupported shell, is
refused with the same usage line.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: the legacy build used for parity
does not register `completion` -- `codeness-legacy completion --help` answers the
top-level help (8491 bytes, measured). This text describes the Rust implementation.
";

// Two more Rust-extension verbs with interactive slash counterparts in legacy
// (`src/commands/provider/index.ts`, `src/commands/compact/index.ts`) but no
// top-level subcommand. Each block below follows the same shape as the nine
// above: it describes `rust/commands.rs::provider_command_with_options` /
// `rust/main.rs::compact_command` (the paths `rust/main.rs` calls for these
// two), and its last lines say legacy has no such subcommand. `provider`'s
// `set` sub-verb writes non-secret fields only (never a credential); `compact`
// asks the provider for a summary and is not a local-only operation.

const PROVIDER_HELP: &str = "Usage: codeness provider
       codeness provider list
       codeness provider info
       codeness provider use <INDEX|ID>
       codeness provider add <NAME> [FORMAT]
       codeness provider rename <INDEX|ID> <NAME>
       codeness provider remove <INDEX|ID>
       codeness provider set <INDEX|ID> [--name NAME] [--format FORMAT] [--base-url URL]
                            [--model MODEL] [--max-tokens N] [--api-key-env ENV]

List, inspect and edit the configured API providers
(rust/commands.rs::provider_command_with_options, rust/commands.rs::provider_command).
Bare `provider` and `provider list` print the saved list, one per line as
  #NNN NAME · FORMAT [*]  (`*` marks the current one). `info` prints the current
provider's name, type, base URL and model. `use` selects a provider by 1-based
index (a leading `#` is accepted) or by id. `add` creates a provider named NAME
in FORMAT (`anthropic`, `openai` or `openai-responses`, default `anthropic`), making
it current if none is. `rename` and `remove` take the same `<INDEX|ID>` target;
removing the current provider promotes the first remaining one, or none. `set`
updates non-secret fields only — a name, format, base URL, model, max tokens or
the NAME of the environment variable holding the key (`--api-key-env`); the key
itself is never accepted or stored. Any other shape prints the usage above and
exits 1. The `set`/`add`/`rename`/`remove` edits require a Rust provider catalog
and are refused (`Codeness provider edits are not migrated`) against a Codeness catalog.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no
`provider` subcommand, only the interactive `/provider` command
(src/commands/provider/index.ts).
";

const COMPACT_HELP: &str = "Usage: codeness compact [INSTRUCTIONS]

Compact the most recent Rust-native session for this working directory:
summarize the conversation up to the current boundary with the configured
provider and replace it with the summary (rust/main.rs::compact_command).
INSTRUCTIONS, when given, are extra guidance for the summarization. Without a
session it errors with `no Rust-native session found in this working
directory`. The provider call is a real request, so a key and network path are
needed; it prints `Compacted conversation: summarized N messages; retained M.`
on success.

Options:
  -h, --help  Show help for this command

This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no
`compact` subcommand, only the interactive `/compact` command
(src/commands/compact/index.ts).
";

const REMOTE_HELP: &str = "\nRemote Control - Connect your local environment to claude.ai/code\n\nUSAGE\n  claude remote-control [options]\nOPTIONS\n  --name <name>                    Name for the session (shown on claude.ai/code)\n  --permission-mode <mode>         Permission mode for spawned sessions\n                                   (acceptEdits, bypassPermissions, default, dontAsk, plan)\n  --debug-file <path>              Write debug logs to file\n  -v, --verbose                    Enable verbose output\n  -h, --help                       Show this help\n\nDESCRIPTION\n  Remote Control allows you to control sessions on your local device from\n  claude.ai/code (https://claude.ai/code). Run this command in the\n  directory you want to work in, then connect from the Claude app or web.\n\nNOTES\n  - You must be logged in with a Claude account that has a subscription\n  - Run `claude` first in the directory to accept the workspace trust dialog\n";

pub fn provider_model_command(args: &GenericArgs, add: bool) -> Result<()> {
    if args.args.is_empty() {
        bail!(
            "usage: codeness {} [PROVIDER_INDEX] <MODEL_ID>",
            if add { "add-model" } else { "remove-model" }
        );
    }
    let path = rust_config_file_path()?;
    let mut config = read_json_object_or_default(&path)?;
    let current_id = config
        .get("current_provider_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let providers = config
        .entry("providers")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    let providers = providers
        .as_array_mut()
        .context("providers must be an array in Rust configuration")?;
    let mut provider_index_value = None;
    let model_start = if args.args.len() > 1
        && args.args[0]
            .trim_start_matches('#')
            .parse::<usize>()
            .is_ok_and(|number| number > 0)
    {
        provider_index_value = Some(args.args[0].clone());
        1
    } else {
        0
    };
    let model = args.args[model_start..].join(" ").trim().to_owned();
    if model.is_empty() {
        bail!(
            "usage: codeness {} [PROVIDER_INDEX] <MODEL_ID>",
            if add { "add-model" } else { "remove-model" }
        );
    }
    let index = match provider_index_value.as_deref() {
        Some(value) => provider_index(value, providers)?,
        None => current_id
            .as_deref()
            .and_then(|id| {
                providers.iter().position(|provider| {
                    provider.get("id").and_then(serde_json::Value::as_str) == Some(id)
                })
            })
            .unwrap_or(0),
    };
    let provider = providers.get_mut(index).context("provider not found")?;
    let provider = provider
        .as_object_mut()
        .context("provider must be an object")?;
    if !provider.contains_key("saved_models") {
        if let Some(legacy) = provider.remove("savedModels") {
            provider.insert("saved_models".into(), legacy);
        }
    }
    let provider_name = provider
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Provider {}", index + 1));
    let model_is_current =
        provider.get("model").and_then(serde_json::Value::as_str) == Some(model.as_str());
    let models = provider
        .entry("saved_models")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
        .context("saved_models must be an array")?;
    let label = format!("#{:03}", index + 1);
    let existing = models
        .iter()
        .any(|entry| entry.as_str() == Some(model.as_str()));
    let message = if add {
        if !existing {
            models.push(serde_json::Value::String(model.clone()));
        }
        // `add-model.ts:50-60` makes the added model the provider's current
        // model even when it was already in the saved list.
        provider.insert("model".into(), serde_json::Value::String(model.clone()));
        format!("Added model {model} to {provider_name} ({label})")
    } else {
        if !existing {
            bail!("saved model not found: {model}");
        }
        models.retain(|entry| entry.as_str() != Some(model.as_str()));
        // `remove-model.ts:46-47`: removing the active model promotes the
        // first remaining saved model, and removing the last one clears it.
        if model_is_current {
            let next = models
                .first()
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            match next {
                Some(next) => {
                    provider.insert("model".into(), serde_json::Value::String(next));
                }
                None => {
                    provider.remove("model");
                }
            }
        }
        format!("Removed model {model} from {provider_name} ({label})")
    };
    let sync_target = provider_index_value
        .clone()
        .unwrap_or_else(|| (index + 1).to_string());
    let create = add
        && provider_index_value
            .as_deref()
            .is_none_or(|value| value.trim_start_matches('#') == "1");
    // Validate the Codeness mirror BEFORE the native write. `Ok(false)` means the
    // Codeness store exists but has no target entry (the mirror is a no-op, as
    // before); an `Err` is the "model not in the saved list" rejection and
    // must leave the native file untouched.
    crate::config::codeness_provider_validate_model(&sync_target, &model, add, create)?;
    write_json_object(&path, &config)?;
    if let Some((provider, is_current)) =
        crate::config::codeness_provider_update_model(&sync_target, &model, add, create)?
    {
        if is_current {
            // Legacy sets or clears `ANTHROPIC_MODEL` when the target is the
            // current provider (`add-model.ts:63-66`, `remove-model.ts:62-68`).
            // SAFETY: process-global mutation; the CLI is single-threaded here.
            unsafe {
                match (add, provider.model.as_deref()) {
                    (true, _) => std::env::set_var("ANTHROPIC_MODEL", &model),
                    (false, Some(next)) => std::env::set_var("ANTHROPIC_MODEL", next),
                    (false, None) => std::env::remove_var("ANTHROPIC_MODEL"),
                }
            }
        }
    }
    println!("{message}");
    Ok(())
}

fn rust_config_file_path() -> Result<std::path::PathBuf> {
    let dir = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(crate::config::home_dir)
        .map(|path| {
            if std::env::var_os("CODENESS_CONFIG_DIR").is_some() {
                path
            } else {
                path.join(".codeness")
            }
        })
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;
    Ok(dir.join("config.json"))
}

fn read_json_object_or_default(
    path: &std::path::Path,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let value: serde_json::Value = serde_json::from_str(&contents)
                .with_context(|| format!("invalid configuration JSON at {}", path.display()))?;
            value
                .as_object()
                .cloned()
                .context("Rust configuration must be a JSON object")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write_json_object(
    path: &std::path::Path,
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let parent = path.parent().context("configuration path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(
        &temporary,
        crate::json::to_string_pretty_js(object, 2)?.into_bytes(),
    )?;
    std::fs::rename(&temporary, path).or_else(|error| {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temporary, path)
        } else {
            Err(error)
        }
    })?;
    Ok(())
}

fn provider_index(value: &str, providers: &[serde_json::Value]) -> Result<usize> {
    if let Ok(number) = value.trim_start_matches('#').parse::<usize>() {
        if number > 0 && number <= providers.len() {
            return Ok(number - 1);
        }
    }
    providers
        .iter()
        .position(|provider| provider.get("id").and_then(serde_json::Value::as_str) == Some(value))
        .context("provider not found")
}

fn sanitize_provider_id(name: &str) -> String {
    let id = name
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || *character == '-' || *character == '_'
        })
        .collect::<String>()
        .to_ascii_lowercase();
    if id.is_empty() { "custom".into() } else { id }
}

/// Usage text for `codeness session`, shared by the missing-sub-command case and
/// the unknown-action fallthrough so the two can never drift apart.
const SESSION_USAGE: &str = "usage: codeness session [list [--dir PATH] [--limit N] [--offset N]|messages SESSION_ID [--limit N] [--offset N] [--include-system]|search <QUERY>|show <SESSION_ID>|rename <SESSION_ID> <NAME>|tag <SESSION_ID> <TAG>|rewind <SESSION_ID> <MESSAGE_COUNT>]";

fn session_command(args: &GenericArgs) -> Result<()> {
    // The action is required, not defaulted. Every branch below slices
    // `[1..]` off `args`, so `unwrap_or("list")` here handed
    // `session_list_command` a slice taken from an empty `Vec` and aborted the
    // process: `codeness session` with no sub-command died with
    // `range start index 1 out of range for slice of length 0` at the
    // `session_list_command` call and exit code 101 — a panic, where the
    // adjacent `messages` arm already answers a missing argument with a usage
    // error. A bare `session` now takes the same usage path as an unknown one.
    let Some(action) = args.args.first().map(String::as_str) else {
        bail!("{}", SESSION_USAGE);
    };
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let store = crate::session::SessionStore::new(paths.data_dir)?;
    match action {
        "list" => session_list_command(&args.args[1..], &store),
        "messages" => session_messages_command(&args.args[1..], &store),
        "rename" if args.args.len() >= 3 => {
            let id = &args.args[1];
            let name = args.args[2..].join(" ");
            rename_session(&store, id, &name)?;
            println!("Session renamed to: {name}");
            Ok(())
        }
        "tag" if args.args.len() >= 3 => {
            let id = &args.args[1];
            let tag = args.args[2..].join(" ");
            let mut session = store.load(id)?;
            let added = toggle_session_tag(&mut session, &tag)?;
            store.save(&session)?;
            if added {
                println!("Tagged session with #{}", tag.trim());
            } else {
                println!("Removed tag #{}", tag.trim());
            }
            Ok(())
        }
        "search" if args.args.len() >= 2 => {
            let query = args.args[1..].join(" ");
            let sessions = store.search(&query)?;
            println!(
                "{}",
                crate::json::to_string_pretty_js(
                    &sessions
                        .into_iter()
                        .map(|session| {
                            serde_json::json!({
                                "id": session.id,
                                "name": session.name,
                                "tag": session.metadata.tag,
                                "created_at": session.created_at,
                                "updated_at": session.updated_at,
                                "message_count": session.messages.len(),
                                "working_directory": session.metadata.cwd,
                            })
                        })
                        .collect::<Vec<_>>(),
                    2,
                )?
            );
            Ok(())
        }
        "rewind" if args.args.len() == 3 => {
            let mut session = store.load(&args.args[1])?;
            let count = args.args[2]
                .parse::<usize>()
                .context("session rewind requires a nonnegative message count")?;
            session.rewind_to(count)?;
            store.save(&session)?;
            println!("Rewound session to {count} messages.");
            Ok(())
        }
        "show" if args.args.len() == 2 => {
            let session = store.load(&args.args[1])?;
            println!(
                "{}",
                crate::json::to_string_pretty_js(
                    &serde_json::json!({
                        "id": session.id,
                        "name": session.name,
                        "created_at": session.created_at,
                        "updated_at": session.updated_at,
                        "message_count": session.messages.len(),
                        "working_directory": session.metadata.cwd,
                        "tag": session.metadata.tag,
                        "migration_warnings": session.metadata.migration_warnings,
                    }),
                    2,
                )?
            );
            Ok(())
        }
        _ => bail!(SESSION_USAGE),
    }
}

fn session_list_command(args: &[String], store: &crate::session::SessionStore) -> Result<()> {
    let mut directory = None;
    let mut limit = None;
    let mut offset = 0usize;
    let mut offset_seen = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--dir" | "--cwd" => {
                if directory.is_some() {
                    bail!("session list: --dir/--cwd may only be supplied once");
                }
                index += 1;
                let value = args.get(index).context("--dir requires a value")?;
                if value.starts_with('-') {
                    bail!("--dir requires a path");
                }
                directory = Some(std::path::PathBuf::from(value));
            }
            "--limit" => {
                if limit.is_some() {
                    bail!("session list: --limit may only be supplied once");
                }
                index += 1;
                let value = args.get(index).context("--limit requires a value")?;
                limit = Some(
                    value
                        .parse::<usize>()
                        .with_context(|| format!("invalid --limit value: {value}"))?,
                );
            }
            "--offset" => {
                if offset_seen {
                    bail!("session list: --offset may only be supplied once");
                }
                offset_seen = true;
                index += 1;
                let value = args.get(index).context("--offset requires a value")?;
                offset = value
                    .parse::<usize>()
                    .with_context(|| format!("invalid --offset value: {value}"))?;
            }
            value if value.starts_with('-') => {
                bail!("unknown session list option: {value}");
            }
            value => bail!("unexpected session list argument: {value}"),
        }
        index += 1;
    }
    let directory = directory
        .map(|path| path.canonicalize().unwrap_or(path))
        .map(|path| path.to_string_lossy().into_owned());
    let sessions = store
        .list()?
        .into_iter()
        .filter(|session| {
            directory.as_deref().is_none_or(|directory| {
                session.working_directory.as_deref().is_some_and(|stored| {
                    let stored = std::path::PathBuf::from(stored);
                    let stored = stored.canonicalize().unwrap_or(stored);
                    if cfg!(windows) {
                        stored.to_string_lossy().eq_ignore_ascii_case(directory)
                    } else {
                        stored.to_string_lossy() == directory
                    }
                })
            })
        })
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .collect::<Vec<_>>();
    let rows = session_summary_rows(sessions)?;
    println!("{}", crate::json::to_string_pretty_js(&rows, 2)?);
    Ok(())
}

/// JSON rows for `session list`: every serialized [`crate::session::SessionSummary`]
/// field the summary already carries (`created_at`/`updated_at` epoch
/// milliseconds, `message_count`, …) plus human-readable `created_at_human` /
/// `updated_at_human` strings beside them. The raw keys stay unchanged so
/// existing consumers are not broken.
fn session_summary_rows(
    sessions: Vec<crate::session::SessionSummary>,
) -> Result<Vec<serde_json::Value>> {
    let mut rows = Vec::with_capacity(sessions.len());
    for summary in sessions {
        let mut value = serde_json::to_value(&summary)
            .with_context(|| format!("could not serialize session {}", summary.id))?;
        if let Some(object) = value.as_object_mut() {
            // Session timestamps are epoch milliseconds (`session::timestamp`);
            // `format_timestamp` takes epoch seconds.
            object.insert(
                "created_at_human".to_owned(),
                serde_json::Value::String(format_timestamp(summary.created_at / 1_000)),
            );
            object.insert(
                "updated_at_human".to_owned(),
                serde_json::Value::String(format_timestamp(summary.updated_at / 1_000)),
            );
        }
        rows.push(value);
    }
    Ok(rows)
}

fn session_messages_command(args: &[String], store: &crate::session::SessionStore) -> Result<()> {
    let id = args
        .first()
        .context(
            "usage: codeness session messages SESSION_ID [--limit N] [--offset N] [--include-system]",
        )?
        .clone();
    if id.starts_with('-') {
        bail!(
            "usage: codeness session messages SESSION_ID [--limit N] [--offset N] [--include-system]"
        );
    }
    let mut limit = None;
    let mut offset = 0usize;
    let mut offset_seen = false;
    let mut include_system = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--limit" => {
                if limit.is_some() {
                    bail!("session messages: --limit may only be supplied once");
                }
                index += 1;
                let value = args.get(index).context("--limit requires a value")?;
                limit = Some(
                    value
                        .parse::<usize>()
                        .with_context(|| format!("invalid --limit value: {value}"))?,
                );
            }
            "--offset" => {
                if offset_seen {
                    bail!("session messages: --offset may only be supplied once");
                }
                offset_seen = true;
                index += 1;
                let value = args.get(index).context("--offset requires a value")?;
                offset = value
                    .parse::<usize>()
                    .with_context(|| format!("invalid --offset value: {value}"))?;
            }
            "--include-system" => {
                if include_system {
                    bail!("session messages: --include-system may only be supplied once");
                }
                include_system = true;
            }
            value if value.starts_with('-') => {
                bail!("unknown session messages option: {value}");
            }
            value => bail!("unexpected session messages argument: {value}"),
        }
        index += 1;
    }
    let session = store.load(&id)?;
    println!(
        "{}",
        crate::json::to_string_pretty_js(
            &session_message_values(&session, include_system, offset, limit),
            2,
        )?
    );
    Ok(())
}

fn session_message_values(
    session: &crate::session::Session,
    include_system: bool,
    offset: usize,
    limit: Option<usize>,
) -> Vec<serde_json::Value> {
    session
        .messages
        .iter()
        .filter(|message| include_system || message.role != "system")
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
        .map(|message| {
            serde_json::json!({
                "role": message.role,
                "content": message.content,
            })
        })
        .collect()
}

pub fn validate_session_name(name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("session name cannot be empty");
    }
    if name.chars().count() > 128 {
        bail!("session name cannot exceed 128 characters");
    }
    if name.chars().any(char::is_control) {
        bail!("session name must not contain control characters");
    }
    Ok(())
}

pub fn suggest_session_name(session: &crate::session::Session) -> Option<String> {
    let prompt = session
        .messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| message.content.trim())
        .filter(|value| !value.is_empty())?;
    let mut words = Vec::new();
    for word in prompt.split_whitespace() {
        let cleaned = word
            .chars()
            .filter(|character| character.is_ascii_alphanumeric() || *character == '-')
            .collect::<String>()
            .to_ascii_lowercase();
        if !cleaned.is_empty() {
            words.push(cleaned);
        }
        if words.len() == 4 {
            break;
        }
    }
    (!words.is_empty()).then(|| words.join("-"))
}

pub fn rename_session(store: &crate::session::SessionStore, id: &str, name: &str) -> Result<()> {
    validate_session_name(name)?;
    let mut session = store.load(id)?;
    session.name = Some(name.trim().to_owned());
    session.touch();
    store.save(&session)
}

pub fn validate_session_tag(tag: &str) -> Result<()> {
    let tag = tag.trim();
    if tag.is_empty() {
        bail!("tag name cannot be empty");
    }
    if tag.chars().count() > 128 {
        bail!("tag name cannot exceed 128 characters");
    }
    if tag.chars().any(char::is_control) {
        bail!("tag name must not contain control characters");
    }
    Ok(())
}

/// Toggle a session tag. Returns true when the tag was added/replaced and
/// false when the same tag was removed.
pub fn toggle_session_tag(session: &mut crate::session::Session, tag: &str) -> Result<bool> {
    validate_session_tag(tag)?;
    let tag = tag.trim();
    let removed = session.metadata.tag.as_deref() == Some(tag);
    session.metadata.tag = (!removed).then(|| tag.to_owned());
    session.touch();
    Ok(!removed)
}

pub fn copy_session_response(session: &crate::session::Session, argument: &str) -> Result<String> {
    let texts = recent_assistant_texts(session);
    if texts.is_empty() {
        bail!("No assistant message to copy");
    }
    let age = if argument.trim().is_empty() {
        0
    } else {
        let value = argument.trim();
        // Legacy `copy.tsx:345` is `const n = Number(arg)` guarded by
        // `Number.isInteger(n) && n >= 1`: JS `Number()` accepts spellings
        // Rust's `usize` parser rejects (`"1.0"`, `"1e1"`, `" 1 "` via trim),
        // and both agree on rejecting `"1.5"`, `"0"` and non-numeric junk.
        // Parse as `f64` to mirror `Number()`'s integer test.
        let number = value
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 1.0 && *n <= usize::MAX as f64);
        let Some(number) = number.map(|n| n as usize) else {
            bail!("Usage: /copy [N] where N is 1 (latest), 2, 3, … Got: {value}");
        };
        if number > texts.len() {
            bail!(
                "Only {} assistant {} available to copy",
                texts.len(),
                if texts.len() == 1 {
                    "message"
                } else {
                    "messages"
                }
            );
        }
        number - 1
    };
    let text = &texts[age];
    let line_count = text.chars().filter(|character| *character == '\n').count() + 1;
    let char_count = text.chars().count();
    let directory = std::env::temp_dir().join("claude");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("could not create copy directory {}", directory.display()))?;
    let path = directory.join("response.md");
    std::fs::write(&path, text)
        .with_context(|| format!("could not write copied response {}", path.display()))?;
    // Live clipboard path (`src/commands/copy/copy.tsx:76-84` calls `setClipboard`):
    // native + OSC52 + tmux passthrough, instead of an inline OSC52 string here.
    print!("{}", crate::tty::clipboard::set_clipboard(text));
    let mut stdout = std::io::stdout();
    std::io::Write::flush(&mut stdout).ok();
    Ok(format!(
        "Copied to clipboard ({char_count} characters, {line_count} lines)\nAlso written to {}",
        path.display()
    ))
}

fn recent_assistant_texts(session: &crate::session::Session) -> Vec<String> {
    const MAX_LOOKBACK: usize = 20;
    let mut texts = Vec::new();
    if !session.rich_history.is_empty() {
        for message in session.rich_history.iter().rev() {
            if message.role != "assistant" {
                continue;
            }
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    crate::api::ContentBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            if !text.is_empty() {
                texts.push(text);
            }
            if texts.len() == MAX_LOOKBACK {
                break;
            }
        }
    }
    if texts.is_empty() {
        for message in session.messages.iter().rev() {
            if message.role == "assistant" && !message.content.trim().is_empty() {
                texts.push(message.content.clone());
            }
            if texts.len() == MAX_LOOKBACK {
                break;
            }
        }
    }
    texts
}

fn print_safe_config_values(value: &serde_json::Value) {
    for key in [
        "api_format",
        "base_url",
        "model",
        "max_tokens",
        "current_provider_id",
    ] {
        if let Some(entry) = value.get(key) {
            println!("{key}: {}", safe_json_scalar(entry));
        }
    }
    if let Some(providers) = value.get("providers").and_then(serde_json::Value::as_array) {
        let ids = providers
            .iter()
            .filter_map(|provider| {
                let id = provider.get("id")?.as_str()?;
                let format = provider
                    .get("api_format")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                Some(format!("{id} ({format})"))
            })
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            println!("providers: {}", ids.join(", "));
        }
    }
    if let Some(headers) = value.get("headers").and_then(serde_json::Value::as_object) {
        let mut names = headers.keys().cloned().collect::<Vec<_>>();
        names.sort();
        println!("custom headers: {}", names.join(", "));
    }
}

fn worktree_command(args: &GenericArgs) -> Result<()> {
    // Parallel spellings `add`/`rm` delegate to the lifecycle handlers, which
    // resolve the worktree by NAME and guard dirty removals. The shipped
    // `create`/`remove` spellings are untouched: `create` prints JSON and
    // `remove` takes a PATH.
    match args.args.first().map(String::as_str) {
        Some("add") if args.args.len() == 2 => {
            let repository = std::env::current_dir()?;
            let worktree = crate::lifecycle::create_git_worktree(&repository, &args.args[1])?;
            println!(
                "{} worktree {} on branch {}",
                if worktree.created {
                    "created"
                } else {
                    "reused"
                },
                worktree.path.display(),
                worktree.branch
            );
            Ok(())
        }
        Some("rm") if (2..=3).contains(&args.args.len()) => {
            let repository = std::env::current_dir()?;
            // A third token is the documented `--force`; anything else used to
            // be silently dropped, removing the worktree without the flag the
            // user thought they passed.
            let force = match args.args.get(2).map(String::as_str) {
                None => false,
                Some("--force") => true,
                Some(other) => {
                    bail!("usage: codeness worktree rm <NAME> [--force] (unknown option {other})")
                }
            };
            let worktree = crate::lifecycle::remove_worktree(&repository, &args.args[1], force)?;
            println!("removed worktree {}", worktree.path.display());
            Ok(())
        }
        Some("create") if (2..=3).contains(&args.args.len()) => {
            let repository = args
                .args
                .get(2)
                .map(std::path::PathBuf::from)
                .unwrap_or(std::env::current_dir()?);
            let worktree = crate::lifecycle::create_git_worktree(&repository, &args.args[1])?;
            println!(
                "{}",
                crate::json::to_string_pretty_js(
                    &serde_json::json!({
                        "path": worktree.path,
                        "branch": worktree.branch,
                        "created": worktree.created,
                    }),
                    2,
                )?
            );
            Ok(())
        }
        Some("remove") if args.args.len() == 2 => {
            let repository = std::env::current_dir()?;
            let path = std::path::PathBuf::from(&args.args[1]);
            let worktree = crate::lifecycle::GitWorktree {
                path,
                branch: String::new(),
                created: false,
            };
            crate::lifecycle::remove_git_worktree(&repository, &worktree)?;
            println!("removed");
            Ok(())
        }
        Some("list" | "ls") if args.args.len() == 1 => {
            let repository = std::env::current_dir()?;
            let worktrees = crate::lifecycle::list_worktrees(&repository)?;
            for worktree in &worktrees {
                println!("{}\t{}", worktree.branch, worktree.path.display());
            }
            Ok(())
        }
        Some("status") if args.args.len() == 1 => {
            let repository = std::env::current_dir()?;
            for line in crate::lifecycle::worktree_status(&repository)? {
                println!("{line}");
            }
            Ok(())
        }
        _ => bail!(
            "usage: codeness worktree create <NAME> [REPOSITORY] | worktree add <NAME> | worktree remove <PATH> | worktree rm <NAME> [--force] | worktree list | worktree status"
        ),
    }
}

fn workspace_command(args: &GenericArgs) -> Result<()> {
    if args.args.is_empty() {
        return workspace_list();
    }

    let verb = args.args[0].as_str();
    let rest = &args.args[1..];

    match verb {
        "list" | "ls" => workspace_list(),
        "create" | "new" => workspace_create(rest),
        "delete" | "rm" => workspace_delete(rest),
        "switch" | "sw" => workspace_switch(rest),
        "current" => workspace_current(),
        "info" => workspace_info(rest),
        "help" => {
            print!("{}", WORKSPACE_HELP);
            Ok(())
        }
        _ => bail!("unknown workspace command: {verb}\nRun '/workspace help' for usage"),
    }
}

fn workspace_list() -> Result<()> {
    let config_home = crate::config::codeness_home()
        .ok_or_else(|| anyhow::anyhow!("could not determine config directory"))?;

    let manager = match crate::workspaces::get_workspace_manager() {
        Ok(mgr) => mgr,
        Err(_) => {
            crate::workspaces::init_workspace_manager(config_home)?;
            crate::workspaces::get_workspace_manager()?
        }
    };

    let workspaces = manager.list_workspaces()?;
    let current = manager.current_workspace()?;

    if workspaces.is_empty() {
        println!("No workspaces configured.");
        println!("\nCreate a workspace with: /workspace create <name> <path>");
        return Ok(());
    }

    println!("Workspaces:");
    for ws in &workspaces {
        let marker = if current.as_ref() == Some(&ws.id) {
            " *"
        } else {
            "  "
        };
        println!(
            "{} {} - {} ({})",
            marker,
            ws.name,
            ws.path.display(),
            format_timestamp(ws.last_accessed)
        );
    }

    if let Some(current_id) = current {
        if let Some(ws) = workspaces.iter().find(|w| w.id == current_id) {
            println!("\nCurrent: {}", ws.name);
        }
    }

    Ok(())
}

fn workspace_create(args: &[String]) -> Result<()> {
    if args.len() < 2 {
        bail!("usage: /workspace create <name> <path> [template]");
    }

    let name = args[0].clone();
    let path = std::path::PathBuf::from(&args[1]);
    let template = args.get(2).cloned();

    let config_home = crate::config::codeness_home()
        .ok_or_else(|| anyhow::anyhow!("could not determine config directory"))?;

    let manager = match crate::workspaces::get_workspace_manager() {
        Ok(mgr) => mgr,
        Err(_) => {
            crate::workspaces::init_workspace_manager(config_home)?;
            crate::workspaces::get_workspace_manager()?
        }
    };

    let id = manager.create_workspace(name.clone(), path.clone(), template)?;
    println!("Created workspace '{}' (id: {})", name, id);
    println!("Path: {}", path.display());
    println!("\nSwitch to it with: /workspace switch {}", name);

    Ok(())
}

fn workspace_delete(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: /workspace delete <name>");
    }

    let name = &args[0];
    let manager = crate::workspaces::get_workspace_manager()?;
    let workspaces = manager.list_workspaces()?;

    let ws = workspaces
        .iter()
        .find(|w| w.name.as_str() == name.as_str() || w.id.as_str() == name.as_str())
        .ok_or_else(|| anyhow::anyhow!("workspace not found: {}", name))?;

    manager.delete_workspace(&ws.id)?;
    println!("Deleted workspace '{}'", ws.name);

    Ok(())
}

fn workspace_switch(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: /workspace switch <name>");
    }

    let name = &args[0];
    let manager = crate::workspaces::get_workspace_manager()?;
    let workspaces = manager.list_workspaces()?;

    let ws = workspaces
        .iter()
        .find(|w| w.name.as_str() == name.as_str() || w.id.as_str() == name.as_str())
        .ok_or_else(|| anyhow::anyhow!("workspace not found: {}", name))?;

    manager.switch_workspace(&ws.id)?;
    println!("Switched to workspace '{}'", ws.name);
    println!("Path: {}", ws.path.display());

    Ok(())
}

fn workspace_current() -> Result<()> {
    let manager = crate::workspaces::get_workspace_manager()?;

    match manager.current_workspace()? {
        Some(id) => {
            if let Some(ws) = manager.get_workspace(&id)? {
                println!("Current workspace: {}", ws.name);
                println!("Path: {}", ws.path.display());
                println!("ID: {}", ws.id);
                println!("Last accessed: {}", format_timestamp(ws.last_accessed));
            } else {
                println!("No current workspace (workspace no longer exists)");
            }
        }
        None => {
            println!("No current workspace");
        }
    }

    Ok(())
}

fn workspace_info(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: /workspace info <name>");
    }

    let name = &args[0];
    let manager = crate::workspaces::get_workspace_manager()?;
    let workspaces = manager.list_workspaces()?;

    let ws = workspaces
        .iter()
        .find(|w| w.name.as_str() == name.as_str() || w.id.as_str() == name.as_str())
        .ok_or_else(|| anyhow::anyhow!("workspace not found: {}", name))?;

    println!("Workspace: {}", ws.name);
    println!("ID: {}", ws.id);
    println!("Path: {}", ws.path.display());
    println!("Created: {}", format_timestamp(ws.created_at));
    println!("Last accessed: {}", format_timestamp(ws.last_accessed));

    if let Some(template) = &ws.template {
        println!("Template: {}", template);
    }

    if !ws.settings.is_empty() {
        println!("\nSettings:");
        for (key, value) in &ws.settings {
            println!("  {}: {}", key, value);
        }
    }

    let state = manager.get_session_state(&ws.id)?;
    if !state.session_ids.is_empty() {
        println!("\nSessions: {}", state.session_ids.len());
        if let Some(last) = &state.last_session_id {
            println!("Last session: {}", last);
        }
    }

    Ok(())
}

fn format_timestamp(ts: u64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let diff = now.saturating_sub(ts);

    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 604800 {
        format!("{}d ago", diff / 86400)
    } else {
        format!("{}w ago", diff / 604800)
    }
}

const WORKSPACE_HELP: &str = r#"Usage: /workspace <command> [args...]

Manage multiple project workspaces.

Commands:
  list, ls              List all workspaces
  create <name> <path>  Create a new workspace
  delete <name>         Delete a workspace
  switch <name>         Switch to a workspace
  current               Show current workspace
  info <name>           Show workspace details
  help                  Show this help

Aliases: /ws

Examples:
  /workspace list
  /workspace create myproject /path/to/project
  /workspace switch myproject
  /workspace delete oldproject
"#;

fn server_command(args: &GenericArgs) -> Result<()> {
    match args.args.first().map(String::as_str) {
        Some("list") if args.args.len() == 1 => {
            let path = server_index_path()?;
            println!(
                "{}",
                crate::json::to_string_pretty_js(&read_server_index(&path)?, 2)?
            );
            return Ok(());
        }
        Some("forget") if args.args.len() == 2 => {
            let path = server_index_path()?;
            let mut index = read_server_index(&path)?;
            let removed = index.remove(&args.args[1]).is_some();
            write_server_index(&path, &index)?;
            println!(
                "{}",
                serde_json::json!({"session_id": args.args[1], "removed": removed})
            );
            return Ok(());
        }
        Some("create") => {}
        Some("connect") => return server_connect(args),
        _ => {
            bail!(
                "usage: codeness server create <URL> [--auth-token TOKEN] [--cwd PATH] | server connect <WS_URL|cc+unix://SOCKET> <PROMPT> | server list | server forget <SESSION_ID>"
            )
        }
    }
    let mut url = None;
    let mut auth_token = None;
    let mut cwd = std::env::current_dir()?;
    let mut skip_permissions = false;
    let mut index = 1;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--auth-token" => {
                index += 1;
                auth_token = Some(
                    args.args
                        .get(index)
                        .context("--auth-token requires a value")?
                        .clone(),
                );
            }
            "--cwd" => {
                index += 1;
                cwd = std::path::PathBuf::from(
                    args.args.get(index).context("--cwd requires a path")?,
                );
            }
            "--dangerously-skip-permissions" => skip_permissions = true,
            value if value.starts_with('-') => bail!("unknown server option {value}"),
            value if url.is_none() => url = Some(value.to_owned()),
            _ => bail!("usage: codeness server create <URL> [--auth-token TOKEN] [--cwd PATH]"),
        }
        index += 1;
    }
    let server_url = url.context("server create requires a URL")?;
    let parsed = reqwest::Url::parse(&server_url)
        .with_context(|| format!("invalid server URL: {server_url}"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.username() != ""
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("server URL must be an http(s) URL without embedded credentials");
    }
    if !cwd.is_dir() {
        bail!("server working directory does not exist: {}", cwd.display());
    }
    let cwd = cwd.canonicalize()?;
    let auth_token = match auth_token {
        Some(token) => Some(token),
        None => rust_bearer_token()?,
    };
    let session = create_direct_connect_session(CreateSessionRequest {
        server_url: &server_url,
        auth_token: auth_token.as_deref(),
        cwd: &cwd,
        dangerously_skip_permissions: skip_permissions,
    })?;
    let session_id = session.config.session_id.clone();
    let ws_url = session.config.ws_url.clone();
    let work_dir = session.work_dir.clone();
    let index_path = server_index_path()?;
    let mut index = read_server_index(&index_path)?;
    index.insert(
        session_id.clone(),
        serde_json::json!({
            "session_id": session_id.clone(),
            "server_url": server_url.clone(),
            "ws_url": ws_url.clone(),
            "work_dir": work_dir.clone(),
            "created_at": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        }),
    );
    write_server_index(&index_path, &index)?;
    println!(
        "{}",
        crate::json::to_string_pretty_js(
            &serde_json::json!({
                "server_url": server_url,
                "session_id": session_id,
                "ws_url": ws_url,
                "work_dir": work_dir,
                "transport": "websocket control plane remains caller-owned",
            }),
            2,
        )?
    );
    Ok(())
}

fn server_connect(args: &GenericArgs) -> Result<()> {
    let mut url = None;
    let mut auth_token = None;
    let mut prompt = Vec::new();
    let mut skip_permissions = false;
    let mut index = 1;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--auth-token" => {
                index += 1;
                auth_token = Some(
                    args.args
                        .get(index)
                        .context("--auth-token requires a value")?
                        .clone(),
                );
            }
            "--dangerously-skip-permissions" => skip_permissions = true,
            value if value.starts_with('-') => bail!("unknown server connect option {value}"),
            value if url.is_none() => url = Some(value.to_owned()),
            value => prompt.push(value.to_owned()),
        }
        index += 1;
    }
    let auth_token = match auth_token {
        Some(token) => Some(token),
        None => rust_bearer_token()?,
    };
    let target =
        url.context("server connect requires a ws://, wss://, cc+unix:// URL, or SESSION_ID")?;
    if prompt.is_empty() {
        bail!("server connect requires a prompt");
    }
    if target.starts_with("cc+unix://") {
        let (socket_path, embedded_token) = normalize_unix_open_target(&target)?;
        let auth_token = auth_token.or(embedded_token);
        // Legacy dials a Unix-domain socket here; that transport was deleted
        // with the non-Windows targets (round 120), so the Windows answer is the
        // old `not(unix)` arm's verbatim refusal. The target is still validated
        // above, which is the part Windows could always reach.
        let _ = (socket_path, auth_token, skip_permissions);
        bail!("cc+unix:// direct-connect sockets require a Unix host");
    }
    let (url, session_id) = if target.starts_with("ws://") || target.starts_with("wss://") {
        (target, String::new())
    } else {
        let index = read_server_index(&server_index_path()?)?;
        let entry = index
            .get(&target)
            .with_context(|| format!("server session not found: {target}"))?;
        let ws_url = entry
            .get("ws_url")
            .and_then(serde_json::Value::as_str)
            .context("server session index entry is missing ws_url")?
            .to_owned();
        (ws_url, target)
    };
    let config = DirectConnectConfig {
        server_url: url.clone(),
        session_id,
        ws_url: url,
        auth_token,
    };
    validate_websocket_transport(&config.ws_url, config.auth_token.as_deref())?;
    run_headless(
        &config,
        &prompt.join(" "),
        skip_permissions,
        &mut std::io::stdout(),
    )?;
    Ok(())
}

fn read_oauth_credential_record(config_home: &Path) -> Result<serde_json::Value> {
    let path = config_home.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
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

fn optional_oauth_credential_record(config_home: &Path) -> Result<Option<serde_json::Value>> {
    let path = config_home.join("oauth.json");
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            read_oauth_credential_record(config_home).map(Some)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| {
            format!(
                "could not inspect OAuth credentials {}; run `codeness auth login` to replace the file",
                path.display()
            )
        }),
    }
}

fn rust_bearer_token() -> Result<Option<String>> {
    let environment = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .or_else(|| std::env::var("ANTHROPIC_AUTH_TOKEN").ok());
    if let Some(token) = environment {
        return Ok((!token.trim().is_empty()).then_some(token));
    }
    let Some(root) = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")))
    else {
        return Ok(None);
    };
    let Some(value) = optional_oauth_credential_record(&root)? else {
        return Ok(None);
    };
    Ok(usable_oauth_access_token(&value))
}

fn usable_oauth_access_token(value: &serde_json::Value) -> Option<String> {
    let expires_at = value.get("expires_at").and_then(serde_json::Value::as_u64);
    if expires_at.is_some_and(|expires_at| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| now.as_secs() >= expires_at)
    }) {
        return None;
    }
    value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn open_command(args: &GenericArgs) -> Result<()> {
    let mut target = None;
    let mut auth_token = None;
    let mut prompt = Vec::new();
    let mut skip_permissions = false;
    let mut output_format = "text";
    let mut index = 0;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--auth-token" => {
                index += 1;
                auth_token = Some(
                    args.args
                        .get(index)
                        .context("--auth-token requires a value")?
                        .clone(),
                );
            }
            "--dangerously-skip-permissions" => skip_permissions = true,
            "-p" | "--print" => {
                if args
                    .args
                    .get(index + 1)
                    .is_some_and(|value| !value.starts_with('-'))
                {
                    index += 1;
                    prompt.push(args.args[index].clone());
                }
            }
            "--output-format" => {
                index += 1;
                output_format = args
                    .args
                    .get(index)
                    .map(String::as_str)
                    .context("--output-format requires a value")?;
            }
            value if value.starts_with("--output-format=") => {
                output_format = &value["--output-format=".len()..];
            }
            value if value.starts_with('-') => bail!("unknown open option: {value}"),
            value if target.is_none() => target = Some(value.to_owned()),
            value => prompt.push(value.to_owned()),
        }
        index += 1;
    }
    if output_format != "text" {
        bail!("codeness open currently supports only --output-format text");
    }
    let target = target.context("usage: codeness open <cc://URL> -p <PROMPT>")?;
    if prompt.is_empty() {
        bail!("codeness open requires a headless prompt with -p");
    }
    if target.starts_with("cc+unix://") {
        let (socket_path, embedded_token) = normalize_unix_open_target(&target)?;
        let auth_token = auth_token.or(embedded_token);
        // Same as the `server connect` site: the Unix-socket transport was
        // deleted with the non-Windows targets (round 120); Windows keeps the
        // verbatim refusal and the target validation above.
        let _ = (socket_path, auth_token, skip_permissions);
        bail!("cc+unix:// direct-connect sockets require a Unix host");
    }
    let (server_url, embedded_token) = normalize_open_target(&target)?;
    let auth_token = auth_token.or(embedded_token);
    let cwd = std::env::current_dir()?;
    let config = if server_url.starts_with("http://") || server_url.starts_with("https://") {
        create_direct_connect_session(CreateSessionRequest {
            server_url: &server_url,
            auth_token: auth_token.as_deref(),
            cwd: &cwd,
            dangerously_skip_permissions: skip_permissions,
        })?
        .config
    } else {
        DirectConnectConfig {
            server_url: server_url.clone(),
            session_id: String::new(),
            ws_url: server_url,
            auth_token,
        }
    };
    validate_websocket_transport(&config.ws_url, config.auth_token.as_deref())?;
    run_headless(
        &config,
        &prompt.join(" "),
        skip_permissions,
        &mut std::io::stdout(),
    )?;
    Ok(())
}

fn server_index_path() -> Result<std::path::PathBuf> {
    Ok(crate::bootstrap::LifecyclePaths::resolve()?
        .config_dir
        .join("server-sessions.json"))
}

fn read_server_index(
    path: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents)
            .with_context(|| format!("invalid server session index {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

fn write_server_index(
    path: &std::path::Path,
    index: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(
        &temporary,
        crate::json::to_string_pretty_js(index, 2)?.into_bytes(),
    )?;
    std::fs::rename(&temporary, path).or_else(|error| {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temporary, path)
        } else {
            Err(error)
        }
    })?;
    Ok(())
}

fn safe_json_scalar(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Null => "null".to_owned(),
        _ => "<object>".to_owned(),
    }
}

/// CLI flag entries for the generated bash completion. Flags are kept here
/// because the command registry owns commands, not options; nothing in this
/// list is a second copy of a list that lives elsewhere.
const COMPLETION_BASH_FLAGS: &str = "--help --version --print --model --base-url --api-format --output-format --input-format --resume --continue --effort --thinking --max-turns --tools --allowed-tools --disallowed-tools";

/// CLI flag entries for the generated zsh completion, already in zsh's
/// `'flag[description]'` form.
const COMPLETION_ZSH_FLAGS: &str = "'--help[Show help]' '--version[Show version]' '--print[Print one response]' \
      '--model[Select model]' '--resume[Resume session]' '--continue[Continue session]' \
      '--effort[Set reasoning effort]' '--thinking[Set thinking mode]' '--max-turns[Limit tool turns]'";

/// CLI flag entries for the generated fish completion.
const COMPLETION_FISH_FLAGS: &str = "complete -c codeness -l help -d 'Show help'
complete -c codeness -l version -d 'Show version'
complete -c codeness -l print -s p -d 'Print one response and exit'
complete -c codeness -l model -d 'Select model'
complete -c codeness -l resume -s r -d 'Resume a Rust session'
complete -c codeness -l continue -s c -d 'Continue the latest Rust session'
complete -c codeness -l effort -d 'Set reasoning effort'
complete -c codeness -l thinking -d 'Set thinking mode'
complete -c codeness -l max-turns -d 'Limit tool turns'
";

/// One command offered by a generated completion script.
///
/// `description` is `None` when nothing in the code describes the name: a CLI
/// subcommand whose clap variant declares no help text, which is every one of
/// them today (see `codeness --help`, where each subcommand's column is empty).
/// Such an entry is offered bare rather than with invented wording, because a
/// hand-typed label is exactly the second copy of the list that let five zsh
/// labels go stale before commit 7dc3cf0.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionEntry {
    name: String,
    description: Option<String>,
}

/// The completion labels of the two namespaces a shell can complete: the CLI
/// subcommands clap accepts (`codeness <name>`) and the slash commands
/// [`crate::command_registry`] advertises (`/name` inside the REPL).
///
/// They are not the same set, and the hand-typed lists this replaced silently
/// mixed them: `mcp`, `server`, `ssh`, `worktree`, `completion` and friends are
/// CLI subcommands the registry does not know, while `memory`, `cost`, `theme`
/// and friends are slash commands clap does not accept (`codeness memory` is
/// parsed as a prompt, not as a subcommand). Offering both is what the previous
/// script did and what shells expect from a single word list; the source of
/// every name is now code, so neither half can drift from it.
fn completion_entries() -> Vec<CompletionEntry> {
    use clap::CommandFactory;

    let mut entries: Vec<CompletionEntry> = crate::command_registry::shown_names_and_aliases()
        .into_iter()
        .filter_map(|name| {
            // `lookup` resolves an alias to its canonical spec. The label is
            // taken only for the canonical name: an alias like `remote` shares
            // its spelling with a CLI subcommand, and printing `/session`'s
            // description against it would tell the user that `codeness remote`
            // does something the CLI subcommand does not do.
            let (spec, availability) = match crate::command_registry::lookup(name) {
                Some(result) => result,
                None => {
                    // Registry inconsistency: advertised name not resolvable.
                    // Skip this entry rather than crashing completions.
                    return None;
                }
            };
            let description = if spec.name == name {
                Some(match availability {
                    crate::command_registry::Availability::Ready => {
                        crate::command_registry::builtin_description(spec.name)
                    }
                    // An unavailable command keeps offering its name but says so
                    // in its own words, and those words come from the registry's
                    // `Availability::Unavailable` reason -- the same text
                    // `crate::slash` appends to a listing for this command. The
                    // description is deliberately not used here: it records what
                    // the command would do, which for `insights` is a promise
                    // this build cannot keep (that is 7dc3cf0's point).
                    crate::command_registry::Availability::Unavailable(reason) => {
                        format!("unavailable: {reason}")
                    }
                })
            } else {
                None
            };
            Some(CompletionEntry {
                name: name.to_owned(),
                description,
            })
        })
        .collect();

    for subcommand in crate::cli_args::Options::command().get_subcommands() {
        let name = subcommand.get_name();
        if !entries.iter().any(|entry| entry.name == name) {
            entries.push(CompletionEntry {
                name: name.to_owned(),
                description: None,
            });
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}

/// Quote one value as a zsh single-quoted literal. `_values` takes one literal
/// per space-separated argument, so the apostrophe in a real description
/// (`copy`'s "Copy Claude's last response…") has to survive as `'\''` or the
/// whole script fails to parse.
///
/// Brackets pass through untouched on purpose: `_values` splits a spec at the
/// FIRST `[`, so a description that contains brackets (`compact`, whose registry
/// text ends "Optional: /compact [instructions for summarization]") stays whole
/// apart from one trailing `]` that zsh itself strips. Rewriting the text to
/// avoid that would break the one property this generator exists to guarantee —
/// the label is the registry's string — so `completion_zsh_labels_match_the_registry`
/// pins the bracket case round-tripping instead.
fn quote_zsh(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Escape one value for a fish double-quoted string. Fish expands `\` and `$`
/// inside double quotes and ends the string at an unescaped `"`, so those three
/// are the whole hazard set (a backtick is NOT special in fish). None of the
/// registry's descriptions contains a `"` or a `$` today; escaping them anyway is
/// what keeps a future description from terminating the literal early.
fn quote_fish(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        if matches!(character, '\\' | '$' | '"') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('"');
    escaped
}

/// Quote one value as a PowerShell single-quoted string, where an embedded
/// apostrophe doubles.
fn quote_powershell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Render the completion script for one shell. Split out of
/// [`completion_command`] so a test can assert on the emitted text instead of
/// only on the exit status.
fn completion_script(shell: &str) -> Result<String> {
    completion_script_from(shell, &completion_entries())
}

/// The renderer, with the entry table handed in.
///
/// The seam exists for the tests: [`completion_entries`] reads
/// [`crate::command_registry::is_advertised`], which follows the legacy
/// `USER_TYPE === 'ant'` gate at call time, so calling it once per shell would
/// let another test's environment mutation change the table between shells and
/// make a cross-shell comparison meaningless. Rendering every shell from one
/// snapshot is what lets the tests assert on real emitted bytes.
fn completion_script_from(shell: &str, entries: &[CompletionEntry]) -> Result<String> {
    let script = match shell {
        "bash" => {
            let names = entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                r#"_codeness_complete() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}"
    local commands="{names}"
    COMPREPLY=( $(compgen -W "$commands {COMPLETION_BASH_FLAGS}" -- "$cur") )
}}
complete -F _codeness_complete codeness
"#
            )
        }
        "zsh" => {
            let mut lines = Vec::with_capacity(entries.len() + 1);
            for entry in entries {
                lines.push(match &entry.description {
                    Some(description) => {
                        format!("{}", quote_zsh(&format!("{}[{}]", entry.name, description)))
                    }
                    None => quote_zsh(&entry.name),
                });
            }
            let mut body = lines.join(" \\\n      ");
            body.push_str(" \\\n      ");
            body.push_str(COMPLETION_ZSH_FLAGS);
            format!(
                "#compdef codeness
_arguments '*: :->args'
case $state in
  args)
    _values 'codeness command' \\
      {body}
    ;;
esac
"
            )
        }
        "fish" => {
            // fish attaches a description to an entire `-a` word list, not to a
            // word inside it, so one line cannot carry both halves of the table
            // without either losing the descriptions or offering every
            // described name twice. Described commands get one line each;
            // undescribed CLI subcommands stay on the single aggregate line the
            // previous script used, which is the only shape that offers them
            // bare.
            let mut script = String::new();
            let bare = entries
                .iter()
                .filter(|entry| entry.description.is_none())
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>();
            if !bare.is_empty() {
                script.push_str(&format!(
                    "complete -c codeness -f -a '{}'\n",
                    bare.join(" ")
                ));
            }
            // `-d` is only emitted where the registry actually describes the
            // command, so a bare CLI subcommand stays bare instead of gaining a
            // placeholder that reads like a description.
            for entry in entries.iter().filter_map(|entry| {
                entry
                    .description
                    .as_ref()
                    .map(|description| (&entry.name, description))
            }) {
                let (name, description) = entry;
                script.push_str(&format!(
                    "complete -c codeness -f -a {} -d {}\n",
                    quote_fish(name),
                    quote_fish(description)
                ));
            }
            script.push_str(COMPLETION_FISH_FLAGS);
            script
        }
        "powershell" | "pwsh" => {
            let names = entries
                .iter()
                .map(|entry| quote_powershell(&entry.name))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "$codenessCommands = @({names})
Register-ArgumentCompleter -Native -CommandName codeness -ScriptBlock {{
    param($wordToComplete, $commandAst, $cursorPosition)
    $codenessCommands | Where-Object {{ $_ -like \"$wordToComplete*\" }} |
        ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }}
}}
"
            )
        }
        _ => bail!("unsupported completion shell {shell}"),
    };
    Ok(script)
}

fn completion_command(args: &GenericArgs) -> Result<()> {
    if args.args.len() > 1 {
        bail!("usage: codeness completion [bash|zsh|fish|powershell]");
    }
    let shell = args
        .args
        .first()
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "bash".to_owned());
    let script = completion_script(&shell)?;
    print!("{script}");
    Ok(())
}


































































































































































































































































































































































































































 

fn service_notice(name: &str, args: &GenericArgs) -> Result<()> {
    match name {
        "doctor" => doctor_command(args),
        "install" => install_command(args),
        "update" if args.args.first().map(String::as_str) == Some("--local") => {
            install_command(&GenericArgs {
                args: args.args[1..].to_vec(),
            })
        }
        // `codeness update` (`src/cli/update.ts`, `src/main.tsx:4368`). The port
        // lives in `rust/update_command.rs`; until now nothing called it, so the
        // verb printed this bail while a complete implementation sat unbuilt at
        // the module graph's edge. `update_command()` exits the process itself
        // (legacy's `update()` resolves and commander exits 0), which is why it
        // returns `!` rather than `Result`.
        "update" => {
            // `update` takes NO arguments and NO options (`src/main.tsx:4368`,
            // `.action(async () => …)` with no `.argument`/`.option`). Commander
            // refuses both shapes before the action runs, measured:
            //   `legacy update help`   -> rc 1, "too many arguments for 'update'.
            //                              Expected 0 arguments but got 1."
            //   `legacy update --bogus` -> rc 1, "unknown option '--bogus'"
            // Accepting and ignoring them would be the silent-accept-and-ignore
            // this CLI's flag guards exist to prevent.
            if let Some(argument) = args.args.first() {
                if argument.starts_with('-') {
                    bail!("unknown option '{argument}'");
                }
                bail!(
                    "too many arguments for 'update'. Expected 0 arguments but got {}.",
                    args.args.len()
                );
            }
            crate::update_command::update_command()
        }
        "remote-control" | "remote" | "sync" | "bridge" => {
            let output = remote_control_args(args)?;
            print!("{output}");
            Ok(())
        }
        "agents" => crate::agents::command(args),
        "auto-mode" => crate::auto_mode::command(args),
        "open" => open_command(args),
        "ssh" => ssh_command(args),
        "export" => export_command(args),
        "setup-token" => crate::auth::setup_token_command(args),
        "server" | "up" | "log" | "error" | "task" => {
            bail!("CodeNess {name} service is unavailable in this build")
        }
        _ => bail!("unknown command {name}"),
    }
}

fn export_command(args: &GenericArgs) -> Result<()> {
    let mut session_id = None;
    let mut output = None;
    let mut stdout = false;
    let mut json = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--session" | "-s" => {
                index += 1;
                session_id = Some(
                    args.args
                        .get(index)
                        .context("--session requires a value")?
                        .clone(),
                );
            }
            "--output" | "-o" => {
                index += 1;
                output = Some(
                    args.args
                        .get(index)
                        .context("--output requires a path")?
                        .clone(),
                );
            }
            "--stdout" => stdout = true,
            "--json" => json = true,
            value if value.starts_with('-') => bail!("unknown export option: {value}"),
            value => positional.push(value.to_owned()),
        }
        index += 1;
    }
    if positional.len() > 2 {
        bail!("usage: codeness export [OUTPUT] | export SESSION_ID OUTPUT");
    }
    if session_id.is_some() && positional.len() == 2 {
        bail!("session id must be supplied either with --session or positionally");
    }
    if positional.len() == 2 {
        session_id = positional.first().cloned();
        output = positional.get(1).cloned();
    } else if positional.len() == 1 {
        if output.is_some() {
            bail!("output path must be supplied either positionally or with --output");
        }
        output = positional.first().cloned();
    }
    if stdout && output.is_some() {
        bail!("--stdout and an output path cannot be combined");
    }
    if stdout && json {
        bail!("--stdout and --json cannot be combined");
    }

    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let locator = crate::session::SessionLocator::new(paths.data_dir)?;
    let session = match session_id.as_deref() {
        Some(id) => locator.load(id)?,
        None => locator
            .latest_for_cwd(&std::env::current_dir()?)?
            .context("no Rust-native session found in this working directory")?,
    };
    let content = render_session_for_export(&session);
    if stdout {
        print!("{content}");
        return Ok(());
    }
    let path = export_session_content(&session, &content, output.as_deref())?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "session_id": session.id,
                "path": path,
                "bytes": content.len(),
            })
        );
    } else {
        println!("Conversation exported to: {}", path.display());
    }
    Ok(())
}

/// Export the active interactive session to the current directory.
pub fn export_session_to_file(
    session: &crate::session::Session,
    filename: Option<&str>,
) -> Result<std::path::PathBuf> {
    let content = render_session_for_export(session);
    export_session_content(session, &content, filename)
}

pub fn export_session_text(session: &crate::session::Session) -> String {
    render_session_for_export(session)
}

pub fn export_default_filename(session: &crate::session::Session) -> String {
    default_export_filename(session)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "conversation.txt".to_owned())
}

fn export_session_content(
    session: &crate::session::Session,
    content: &str,
    requested: Option<&str>,
) -> Result<std::path::PathBuf> {
    export_session_content_in(&std::env::current_dir()?, session, content, requested)
}

/// The same write against an explicit working directory, so the tests stay
/// hermetic instead of depending on the process cwd.
fn export_session_content_in(
    cwd: &std::path::Path,
    session: &crate::session::Session,
    content: &str,
    requested: Option<&str>,
) -> Result<std::path::PathBuf> {
    // `export.tsx:58`: `const filename = args.trim()`. An empty argument means
    // "no filename", which legacy answers with the ExportDialog prefilled from
    // `defaultFilename` (`:75-89`); with no dialog the default is written.
    let path = match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some(filename) => join_export_path(cwd, &export_filename_with_txt(filename)?),
        None => cwd.join(default_export_filename(session)),
    };
    write_export_atomically(&path, content.as_bytes())
        .with_context(|| format!("could not write export file {}", path.display()))?;
    Ok(path)
}

/// Write an export through a sibling temporary file, so an interrupted or
/// failed replacement never truncates an existing export. This preserves the
/// ordinary-file permission bits where the platform exposes them. A symlink is
/// deliberately not replaced: on Windows `NamedTempFile::persist` can replace
/// an existing file but symlink replacement has different privilege and target
/// semantics. As with the old `fs::write`, failures leave the export path and
/// any symlink target untouched.
fn write_export_atomically(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let existing = std::fs::symlink_metadata(path).ok();
    if existing
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
    {
        // `fs::write` follows a symlink. Replacing its directory entry would
        // silently change that behavior and could destroy a user-managed link.
        // Keep this exceptional case on the original write path; regular files
        // use the atomic replacement below.
        return std::fs::write(path, contents).map_err(Into::into);
    }

    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("could not create a temporary file in {}", parent.display()))?;
    if let Some(metadata) = &existing {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())
            .with_context(|| format!("could not preserve permissions for {}", path.display()))?;
    }
    temporary
        .write_all(contents)
        .with_context(|| format!("could not write {}", temporary.path().display()))?;
    temporary
        .as_file()
        .sync_all()
        .with_context(|| format!("could not flush {}", temporary.path().display()))?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not commit export file {}", path.display()))?;
    Ok(())
}

/// Legacy's extension rule (`export.tsx:60`): `filename.endsWith('.txt')`
/// keeps the name, otherwise `filename.replace(/\.[^.]+$/, '') + '.txt'`. A
/// trailing extension is therefore *replaced*, never appended to — `notes.md`
/// lands in `notes.txt` and not in `notes.md.txt` — and because `endsWith` is
/// case-sensitive a `NOTES.TXT` becomes `NOTES.txt`.
fn export_filename_with_txt(value: &str) -> Result<String> {
    if value.contains('\0') {
        bail!("export filename must not contain NUL");
    }
    if value.ends_with(".txt") {
        return Ok(value.to_owned());
    }
    // `/\.[^.]+$/` is anchored at the end, so the match starts at the last dot
    // and only when a non-empty, dot-free run follows it.
    Ok(match value.rfind('.') {
        Some(index) if index + 1 < value.len() && !value[index + 1..].contains('.') => {
            format!("{}.txt", &value[..index])
        }
        _ => format!("{value}.txt"),
    })
}

/// Legacy `join(getCwd(), finalFilename)` (`export.tsx:61`) is Node's
/// `path.join`: concatenate, then normalize lexically. That is not
/// `path.resolve` — a second argument that looks absolute only stays a
/// component of the cwd (`join('/work', '/notes')` is `/work/notes`) — while
/// `..` still walks upward and may leave the cwd (`join('/work', '../notes')`
/// is `/notes`). Rust's `Path::join` replaces the base in the absolute case,
/// so the segments are rebuilt here.
fn join_export_path(cwd: &std::path::Path, name: &str) -> std::path::PathBuf {
    let mut joined = cwd.to_path_buf();
    for component in std::path::Path::new(name).components() {
        match component {
            std::path::Component::CurDir => {}
            // `PathBuf::pop` refuses to leave a root, which is Node's rule for
            // a leading `..` on an already-rooted path.
            std::path::Component::ParentDir => {
                joined.pop();
            }
            // Node keeps a drive letter as a literal segment instead of
            // restarting the path at it; the write then fails on the invalid
            // character, which is what legacy's `writeFileSync` does too.
            std::path::Component::Prefix(prefix) => joined.push(prefix.as_os_str()),
            std::path::Component::RootDir => {}
            std::path::Component::Normal(part) => joined.push(part),
        }
    }
    joined
}

fn default_export_filename(session: &crate::session::Session) -> std::path::PathBuf {
    let first_prompt = session
        .messages
        .iter()
        .find(|message| message.role == "user")
        .map(|message| message.content.trim())
        .filter(|value| !value.is_empty())
        .map(|value| value.lines().next().unwrap_or_default());
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let stem = first_prompt
        .map(sanitize_export_stem)
        .filter(|value| !value.is_empty())
        .map(|value| format!("conversation-{timestamp}-{value}"))
        .unwrap_or_else(|| format!("conversation-{timestamp}"));
    std::path::PathBuf::from(format!("{stem}.txt"))
}

fn sanitize_export_stem(value: &str) -> String {
    let mut result = String::new();
    let mut previous_dash = false;
    for character in value.chars().take(50) {
        if character.is_ascii_alphanumeric() {
            result.push(character.to_ascii_lowercase());
            previous_dash = false;
        } else if character.is_ascii_whitespace() || character == '-' {
            if !result.is_empty() && !previous_dash {
                result.push('-');
                previous_dash = true;
            }
        }
    }
    result.trim_end_matches('-').to_owned()
}

fn render_session_for_export(session: &crate::session::Session) -> String {
    let mut output = String::new();
    if session.rich_history.is_empty() {
        for message in &session.messages {
            append_export_section(&mut output, &message.role, &message.content);
        }
    } else {
        for message in &session.rich_history {
            if message.role == "system" {
                continue;
            }
            for block in &message.content {
                match block {
                    crate::api::ContentBlock::Text(text) => {
                        append_export_section(&mut output, &message.role, text);
                    }
                    crate::api::ContentBlock::Reasoning(text)
                    | crate::api::ContentBlock::Thinking { thinking: text, .. } => {
                        append_export_section(&mut output, "reasoning", text);
                    }
                    // Opaque by construction: there is no text to export.
                    crate::api::ContentBlock::RedactedThinking { .. } => {}
                    crate::api::ContentBlock::ResponsesReasoning(item) => {
                        append_export_section(&mut output, "reasoning summary", &item.summary_text());
                    }
                    crate::api::ContentBlock::ToolUse(call) => {
                        let input = crate::json::to_string_pretty_js(&call.input, 2)
                            .unwrap_or_else(|_| call.input.to_string());
                        append_export_section(&mut output, &format!("tool {}", call.name), &input);
                    }
                    crate::api::ContentBlock::ToolResult(result) => {
                        let label = if result.is_error {
                            format!("tool result {} (error)", result.id)
                        } else {
                            format!("tool result {}", result.id)
                        };
                        append_export_section(&mut output, &label, &result.content);
                    }
                    crate::api::ContentBlock::Image(url) => {
                        append_export_section(&mut output, "image", url);
                    }
                    // The PDF payload is base64 binary, not exportable text; the
                    // block itself is still a media block on the wire.
                    crate::api::ContentBlock::Document { .. } => {}
                    crate::api::ContentBlock::ToolReferences { id, names } => {
                        append_export_section(
                            &mut output,
                            &format!("tool references {id}"),
                            &names.join("\n"),
                        );
                    }
                    crate::api::ContentBlock::InstructionAttachment { path, content } => {
                        append_export_section(
                            &mut output,
                            &format!("instructions {path}"),
                            content,
                        );
                    }
                }
            }
        }
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output
}

fn append_export_section(output: &mut String, role: &str, content: &str) {
    if content.trim().is_empty() {
        return;
    }
    let label = match role {
        "user" => "User",
        "assistant" => "Assistant",
        "reasoning" => "Reasoning",
        other => other,
    };
    output.push_str(label);
    output.push_str(":\n");
    output.push_str(content.trim_end());
    output.push_str("\n\n");
}

fn install_command(args: &GenericArgs) -> Result<()> {
    let mut force = false;
    let mut target: Option<&str> = None;
    for argument in &args.args {
        match argument.as_str() {
            "--force" => force = true,
            value if value.starts_with("--") => {
                bail!("usage: codeness install [--force] [target] (unknown option {value})")
            }
            value if target.is_none() => target = Some(value),
            value => {
                bail!("usage: codeness install [--force] [target] (unexpected argument {value})")
            }
        }
    }
    if let Some(target) = target {
        bail!(
            "installing {target} is unavailable: this fork has no release endpoint; \
             build from source, or run `codeness install` without a target to install \
             the running binary"
        );
    }
    let source = std::env::current_exe().context("could not locate the current codeness binary")?;
    let destination_dir = std::env::var_os("CODENESS_INSTALL_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".local").join("bin")))
        .context("cannot locate an install directory; set CODENESS_INSTALL_DIR")?;
    let name = if cfg!(windows) {
        "codeness.exe"
    } else {
        "codeness"
    };
    let destination = destination_dir.join(name);
    install_binary_from(&source, &destination, force)?;
    println!("Installed CodeNess binary at {}", destination.display());
    // Legacy's `/install` hands the freshly installed tree to `checkInstall(true)`
    // once the copy lands (`src/commands/install.tsx:129-137`) and renders one
    // line per `SetupMessage.message` (`:178-188`). The same call, same order.
    crate::update_command::record_install_method("native");
    for message in run_install_setup_check(&destination) {
        println!("{}", message.message);
    }
    // `installLatest` runs `void cleanupOldVersions()` after a successful
    // install (`nativeInstaller/installer.ts:1009`); `codeness install` reaches
    // the same sweep, which collects a renamed `codeness.exe.old.{n}` left by an
    // earlier update.
    crate::update_command::cleanup_after_install(&destination);
    // `cleanupShellAliases` (`nativeInstaller/installer.ts:1489-1519`) removes
    // the installer's own `alias claude=…` from each startup file. A one-shot
    // `codeness install` only reports it, matching the doctor report and leaving
    // the user's files untouched.
    let shell_paths =
        crate::tools::shell_tools::shell_config::shell_config_paths_from_environment();
    let installer = crate::tools::shell_tools::shell_config::local_claude_path_from_environment();
    if let (Some(paths), Some(installer)) = (shell_paths, installer) {
        let files =
            crate::tools::shell_tools::shell_config::installer_alias_files(&paths, &installer);
        for file in files {
            println!(
                "Shell alias: installer alias present in {} (run: unalias claude)",
                file.display()
            );
        }
    }
    Ok(())
}

fn install_binary_from(
    source: &std::path::Path,
    destination: &std::path::Path,
    force: bool,
) -> Result<()> {
    let source = source
        .canonicalize()
        .with_context(|| format!("could not resolve source binary {}", source.display()))?;
    if !source.is_file() {
        bail!("source binary is not a file: {}", source.display());
    }
    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                bail!(
                    "destination is a symbolic link: {} (refusing to install through it)",
                    destination.display()
                );
            }
            let existing = destination
                .canonicalize()
                .unwrap_or_else(|_| destination.to_path_buf());
            if existing == source {
                return Ok(());
            }
            if !force {
                bail!(
                    "destination already exists: {} (use --force to replace it)",
                    destination.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "could not inspect install destination {}",
                    destination.display()
                )
            });
        }
    }
    let parent = destination
        .parent()
        .context("install destination has no parent")?;
    std::fs::create_dir_all(parent)?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let now_ms = i64::try_from(now_ms).unwrap_or(i64::MAX);
    crate::update_command::stage_update(&source, destination, now_ms, &|message| {
        eprintln!("{message}");
    })
}

/// The ambient facts [`crate::native_installer::check_install`] reads, split
/// from the process so a command test can drive a temp install tree.
struct InstallSetupEnv<'a> {
    /// `getCurrentInstallationType()` in `checkInstall`'s vocabulary:
    /// `native` / `package-manager` / `development`.
    installation_type: &'a str,
    /// `config.installMethod`, absent when it is not set.
    config_install_method: Option<&'a str>,
    /// `getPlatform()` — the `win32-x64` namespace, not `windows`.
    platform: &'a str,
    /// `process.env.PATH`.
    path_env: Option<&'a str>,
    /// `process.env.DISABLE_INSTALLATION_CHECKS`.
    checks_disabled: Option<&'a str>,
    shell_config_path: Option<&'a str>,
    home_dir: Option<&'a str>,
}

/// `checkInstall(true)` (`src/commands/install.tsx:133`). The caller renders
/// one line per `SetupMessage.message`, which is exactly what the TUI does
/// (`:178-188`); `force` is legacy's own argument for the install path.
fn install_setup_messages(
    dirs: &crate::native_installer::BaseDirectories,
    env: &InstallSetupEnv<'_>,
) -> Vec<crate::native_installer::SetupMessage> {
    crate::native_installer::check_install(&crate::native_installer::CheckInstallInput {
        force: true,
        installation_checks_disabled: env.checks_disabled,
        installation_type: env.installation_type,
        config_install_method: env.config_install_method,
        platform: env.platform,
        dirs,
        path_env: env.path_env,
        shell_config_path: env.shell_config_path,
        home_dir: env.home_dir,
    })
}

/// [`install_setup_messages`] over the live process and the install tree
/// `codeness install` just wrote.
fn run_install_setup_check(
    destination: &std::path::Path,
) -> Vec<crate::native_installer::SetupMessage> {
    let Some(dirs) = crate::update_command::install_directories(destination) else {
        return Vec::new();
    };
    let configured = crate::config::SettingsPaths::resolve()
        .ok()
        .map(|paths| config_install_method(Some(&paths)));
    let config_install_method = configured.as_deref().filter(|value| *value != "not set");
    let platform = crate::update_command::installer_platform();
    let path_env = std::env::var("PATH").ok();
    let checks_disabled = std::env::var("DISABLE_INSTALLATION_CHECKS").ok();
    let home = crate::config::home_dir().map(|path| path.display().to_string());
    install_setup_messages(
        &dirs,
        &InstallSetupEnv {
            installation_type: installation_type_for_checks(installation_type()),
            config_install_method,
            platform: &platform,
            path_env: path_env.as_deref(),
            checks_disabled: checks_disabled.as_deref(),
            // The Unix PATH hint needs `getShellConfigPaths()[getShellType()]`;
            // `check_install` picks the Windows arm from the platform string,
            // which this Windows-only build always produces.
            shell_config_path: None,
            home_dir: home.as_deref(),
        },
    )
}

/// `checkInstall`'s `installationType` input: [`installation_type`]'s display
/// spelling mapped back onto legacy's enum (`native`, not `native (Rust CLI)`).
fn installation_type_for_checks(display: &str) -> &'static str {
    match display {
        "development" => "development",
        "package-manager" => "package-manager",
        _ => "native",
    }
}

/// Reclassify legacy's optional remote option before the bridge fast path.
/// Print mode parses it with the ordinary options; `-p`/`--print` is never its
/// value. One following non-option is the name; `--remote` carries it through
/// the existing parser and print path. `main.rs` owns re-entry into startup.
pub fn remote_control_print_argv(argv: &[String]) -> Option<Vec<String>> {
    if argv.get(1).map(String::as_str) != Some("remote-control")
        || !argv.iter().any(|arg| arg == "-p" || arg == "--print")
    {
        return None;
    }
    let index = 1;
    let mut rewritten = Vec::with_capacity(argv.len() - 1);
    rewritten.extend_from_slice(&argv[..index]);
    rewritten.push("--remote".to_owned());
    let tail = &argv[index + 1..];
    if let Some((name, rest)) = tail.split_first()
        && !name.starts_with('-')
    {
        rewritten.push(name.clone());
        rewritten.extend_from_slice(rest);
    } else {
        rewritten.extend_from_slice(tail);
    }
    Some(rewritten)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remote_control_command(argv: &[String]) -> Result<String> {
    let mut args = argv.iter().skip(1).cloned().collect::<Vec<_>>();
    if args.first().is_some_and(|arg| {
        matches!(
            arg.as_str(),
            "remote-control" | "rc" | "remote" | "sync" | "bridge"
        )
    }) {
        args.remove(0);
    }
    remote_control_args(&GenericArgs { args })
}

fn remote_control_args(args: &GenericArgs) -> Result<String> {
    let config_dir = crate::auth::config_dir()?;
    remote_control_args_at(args, &config_dir)
}

fn remote_control_args_at(args: &GenericArgs, config_dir: &std::path::Path) -> Result<String> {
    if args.args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(crate::bridge_main::help_text(
            crate::bridge_main::KAIROS_FEATURE_ON,
            false,
            &crate::bridge_main::EXTERNAL_PERMISSION_MODES,
        ));
    }
    if args.args.iter().any(|arg| arg == "-p" || arg == "--print") {
        if let Some(unknown) = args.args.iter().find(|arg| {
            arg.starts_with('-')
                && !matches!(
                    arg.as_str(),
                    "-p" | "--print" | "--remote" | "--remote-control" | "--rc"
                )
        }) {
            bail!("Unknown argument: {unknown}\nRun 'claude remote-control --help' for usage.");
        }
        // `main.tsx:3889-3895`: print skips subcommand registration entirely.
        // The main-loop wrapper consumes the optional name and runs the normal
        // print session; this command-level seam must not reject `-p` or auth
        // gate it as the bridge host.
        return Ok(String::new());
    }
    let connect = args.args.first().map(String::as_str) == Some("connect");
    let operands = args.args.clone();
    let parsed = crate::bridge_main::parse_args(&operands);
    if parsed.help {
        return Ok(crate::bridge_main::help_text(
            crate::bridge_main::KAIROS_FEATURE_ON,
            false,
            &crate::bridge_main::EXTERNAL_PERMISSION_MODES,
        ));
    }
    if let Some(error) = parsed.error {
        bail!("{error}");
    }
    if connect {
        return server_connect(args).map(|()| String::new());
    }
    if crate::auth::stored_access_token(config_dir).is_none() {
        bail!("Not logged in. Run `codeness auth login` first.");
    }
    bail!("CodeNess remote-control transport is unavailable in this build")
}

// ---------------------------------------------------------------------------
// `codeness doctor`
//
// Legacy registers `program.command('doctor')` with NO options and NO
// arguments (`src/main.tsx:4352-4360`) and its action renders the ink `Doctor`
// screen. There is no `--details` flag in legacy — measured, not inferred:
// `grep -rn -- '--details' src/main.tsx src/commands/doctor/ src/screens/Doctor.tsx`
// is empty, and the declaration carries no `.option(...)` at all.
//
// The grammar below is a port of commander 14.0.3's `_parseCommand` /
// `parseOptions` / `_outputHelpIfRequested` as applied to that declaration,
// captured by driving the real commander with the same program setup
// (`src/main.tsx:908-977`: `configureHelp({sortSubcommands,sortOptions})`,
// `enablePositionalOptions()`, `.argument('[prompt]', …)`,
// `.helpOption('-h, --help', …)`). The captures are reproduced verbatim in
// `tests/doctor_lane_r83.rs` and in `.loop/r83-doctor/commander-probe.txt`.
//
// Presentation: legacy draws a multi-pane ink screen; this TUI is structurally
// different (`docs/rust-rewrite/FEATURE_INVENTORY.md` §8), so the port emits the
// same FACTS as plain text lines, prefixed with legacy's own `└` sub-item glyph
// where a section is named. The facts legacy computes in
// `getDoctorDiagnostic` (`src/utils/doctorDiagnostic.ts:540-625`) and renders in
// `src/screens/Doctor.tsx:250-330` are: installation type, version, install
// path/invoked binary, config install method, ripgrep status + mode vocabulary,
// auto-update channel, dist tags, and version locks.
// ---------------------------------------------------------------------------

/// What `codeness doctor <argv>` resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoctorInvocation {
    /// The action runs: `doctor` on its own, or with the `--` separator and
    /// nothing after it (`doctor --`, measured rc 0).
    Run,
    /// `--help`/`-h` anywhere in the operand list, which commander scans for
    /// AFTER parsing: `doctor --bogus -h` still prints help at rc 0.
    Help,
}

/// Why `codeness doctor <argv>` did not parse, carrying legacy's exact bytes.
///
/// Every variant is a byte-for-byte reproduction of a commander error the probe
/// captured, including the `(Did you mean …)` line commander appends for a
/// close misspelling of `--help` (the only option `doctor` exposes, so the only
/// possible suggestion).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoctorParseError {
    /// `error: unknown option '--details'` — any token that looks like an
    /// option and is not `--help`/`-h`.
    UnknownOption { flag: String, suggestion: String },
    /// `error: too many arguments for 'doctor'. Expected 0 arguments but got N.`
    /// — any operand, including a negative number (`-1`), which commander
    /// treats as an operand on a leaf command with no digit-named options.
    TooManyArguments { got: usize },
}

impl DoctorParseError {
    pub fn message(&self) -> String {
        match self {
            Self::UnknownOption { flag, suggestion } => {
                format!("error: unknown option '{flag}'{suggestion}")
            }
            Self::TooManyArguments { got } => format!(
                "error: too many arguments for 'doctor'. Expected 0 arguments but got {got}."
            ),
        }
    }
}

/// `maybeOption` (`command.js:1761`): longer than one character and starts with
/// `-`. A bare `-` is an operand, which is why `doctor -` reports excess
/// arguments rather than an unknown option.
fn doctor_maybe_option(token: &str) -> bool {
    token.len() > 1 && token.starts_with('-')
}

/// `negativeNumberArg` (`command.js:1763-1772`): `-<number>` is an OPERAND on a
/// leaf command that declares no digit-named short option. `doctor` declares
/// none, so `-1`, `-1.5`, `-1e+3` and `-0.5` are operands, while `-1E3` (capital
/// E), `-1x` and `-.` are unknown options. The regex is commander's own:
/// `^-(\d+|\d*\.\d+)(e[+-]?\d+)?$`.
fn doctor_negative_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    let digits_a = take_digits(bytes, &mut index);
    let mut had_mantissa = false;
    if digits_a > 0 {
        had_mantissa = true;
    }
    // The alternation is `\d+` OR `\d*\.\d+`; we have consumed the first run of
    // digits, which both branches accept as a prefix.
    if index < bytes.len() && bytes[index] == b'.' {
        let after_dot = index + 1;
        let mut probe = after_dot;
        let digits_b = take_digits(bytes, &mut probe);
        if digits_b == 0 {
            // `\d*\.\d+` requires at least one digit after the dot; `\d+` alone
            // cannot be followed by a stray dot.
            return false;
        }
        // Consume the decimal arm fully (the `\d+` prefix digits plus the dot
        // and its digits), so the optional exponent is matched after it.
        index = probe;
        had_mantissa = true;
    }
    if !had_mantissa {
        return false;
    }
    if index < bytes.len() && bytes[index] == b'e' {
        let mut probe = index + 1;
        if probe < bytes.len() && (bytes[probe] == b'+' || bytes[probe] == b'-') {
            probe += 1;
        }
        let exponent_digits = take_digits(bytes, &mut probe);
        if exponent_digits == 0 {
            return false;
        }
        index = probe;
    }
    index == bytes.len()
}

fn take_digits(bytes: &[u8], index: &mut usize) -> usize {
    let start = *index;
    while *index < bytes.len() && bytes[*index].is_ascii_digit() {
        *index += 1;
    }
    *index - start
}

/// `_outputHelpIfRequested` (`command.js:2686-2694`): the FIRST token in the
/// received list matching the help option wins, and it runs before the excess
/// argument check — which is why `doctor extra --help` prints help at rc 0 while
/// `doctor -- --help` does not (`--` stops option parsing, so the `--help` is an
/// operand).
fn doctor_help_requested(scanned: &[String]) -> bool {
    scanned
        .iter()
        .any(|token| matches!(token.as_str(), "--help" | "-h"))
}

/// `parseOptions` (`command.js:1749-1867`) for a leaf command whose only option
/// is the implicit `-h, --help`.
///
/// `separated` carries the raw tokens a literal `--` in the user's argv put
/// behind the separator. They are OPERANDS whatever they look like — that is
/// commander's own arm (`command.js:1786-1790`: `dest.push(...args.slice(i))`)
/// — which is why `doctor -- --help` reports one excess argument rather than
/// printing help. The CLI cannot recover this fact from `args.args` alone,
/// because clap consumes the separator token before the handler sees it;
/// [`doctor_separator_tail`] reconstructs it from the process argv.
///
/// Precedence, in commander's order (`_parseCommand`, `command.js:1585-1599`):
/// the help scan over the UNKNOWN list runs first, then the first unknown option
/// is reported, then the excess-argument count. That is why `doctor --bogus -h`
/// prints help at rc 0 while `doctor --bogus` reports the option.
pub fn parse_doctor_args(
    argv: &[String],
    separated: Option<&[String]>,
) -> Result<DoctorInvocation, DoctorParseError> {
    let mut operands: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    // Once an unrecognised option appears, `dest` switches to the unknown list
    // and every later plain token joins it too (`command.js:1850-1858`).
    let mut dest_unknown = false;
    let mut index = 0usize;
    while index < argv.len() {
        let token = &argv[index];
        index += 1;
        if doctor_maybe_option(token) && !doctor_negative_number(token) {
            // `-h`/`--help` are NOT consumed here. Legacy's help option is
            // created by `helpOption('-h, --help', …)` and never registered, so
            // the scanner rejects it into the unknown list and the help check
            // reads that list afterwards. That is exactly why help outranks an
            // unknown option and an excess argument.
            unknown.push(token.clone());
            dest_unknown = true;
            continue;
        }
        if dest_unknown {
            unknown.push(token.clone());
        } else {
            operands.push(token.clone());
        }
    }
    if let Some(tail) = separated {
        // `command.js:1786-1790`: `if (dest === unknown) dest.push(arg);
        // dest.push(...args.slice(i));`. When an unknown option came first the
        // separator token AND everything behind it land in the unknown list — so
        // `doctor --bogus -- --help` still prints help. Otherwise they are
        // operands, so `doctor -- --help` is one excess argument.
        if dest_unknown {
            unknown.push("--".to_owned());
            unknown.extend(tail.iter().cloned());
        } else {
            operands.extend(tail.iter().cloned());
        }
    }
    if doctor_help_requested(&unknown) {
        return Ok(DoctorInvocation::Help);
    }
    if let Some(flag) = unknown.iter().find(|token| token.as_str() != "--") {
        return Err(DoctorParseError::UnknownOption {
            flag: flag.clone(),
            suggestion: doctor_suggestion(flag),
        });
    }
    if !operands.is_empty() {
        return Err(DoctorParseError::TooManyArguments {
            got: operands.len(),
        });
    }
    Ok(DoctorInvocation::Run)
}

/// The raw argv tokens behind the first literal `--` after the `doctor` verb.
///
/// clap and commander disagree about the separator when a positional precedes
/// it: commander ALWAYS consumes the first `--` (`command.js:1786-1790`) and
/// hands the tokens behind it down as operands, while clap removes the separator
/// only when nothing positional has been seen yet. Measured on this binary
/// through `export`, which echoes its parsed tail:
///
/// * `export -- x`      -> args `["x"]`          (separator dropped)
/// * `export A -- x`    -> args `["A", "--", "x"]` (separator kept)
/// * `export -- -- x`   -> args `["--", "x"]`     (first dropped, second kept)
///
/// So `argv` alone cannot say which `--` is THE separator. The raw process argv
/// can, and it is re-read here for the same reason `effective_policy_options`
/// re-reads it.
///
/// Returns `(prefix, tail)`; `tail` is `Some` only when a separator was found and
/// the tokens behind it were located in `argv`. With no separator, or when the
/// reconstruction does not line up, the parser behaves as it did before.
fn doctor_split_at_separator(argv: &[String]) -> (Vec<String>, Option<Vec<String>>) {
    let raw: Vec<String> = std::env::args().collect();
    let Some(verb) = raw.iter().position(|token| token == "doctor") else {
        return (argv.to_vec(), None);
    };
    let tail = &raw[verb + 1..];
    let Some(separator) = tail.iter().position(|token| token == "--") else {
        return (argv.to_vec(), None);
    };
    let behind: Vec<String> = tail[separator + 1..].to_vec();
    // Case 1: clap KEPT the separator because a positional preceded it. The
    // tokens after it are then exactly the raw tail, so the match is exact.
    if let Some(index) = argv.iter().position(|token| token == "--")
        && argv[index + 1..] == behind[..]
    {
        return (argv[..index].to_vec(), Some(behind));
    }
    // Case 2: clap DROPPED the separator, so the tail is a plain suffix of what
    // it produced. A `--` inside that suffix is an ordinary operand and must NOT
    // be mistaken for the separator (`doctor -- -- --help`).
    if behind.len() > argv.len() {
        return (argv.to_vec(), None);
    }
    let split = argv.len() - behind.len();
    if argv[split..] != behind[..] {
        return (argv.to_vec(), None);
    }
    (argv[..split].to_vec(), Some(behind))
}

/// `suggestSimilar` over the only option `doctor` exposes.
///
/// The candidate pool is `visibleOptions(command)` plus the ancestor walk
/// (`command.js:2075-2093`) — but that walk `do { … } while (command &&
/// !command._enablePositionalOptions)` stops at the FIRST command carrying
/// `_enablePositionalOptions`, and `doctor` inherits it from the program
/// (`src/main.tsx:908`), so the program's ~60 global flags are never offered.
/// Measured: `doctor --verbos`, `--print` and `--model` all answer with no
/// suggestion at all.
fn doctor_suggestion(flag: &str) -> String {
    if !flag.starts_with("--") {
        // `unknownOption` only suggests for a `--` word (`command.js:2079`).
        return String::new();
    }
    crate::auth::suggest_similar(flag, &["--help"])
}

/// `codeness doctor` — legacy's health report as non-interactive text.
pub fn doctor_command(args: &GenericArgs) -> Result<()> {
    let (argv, separated) = doctor_split_at_separator(&args.args);
    match parse_doctor_args(&argv, separated.as_deref()) {
        Ok(DoctorInvocation::Help) => {
            print!("{DOCTOR_HELP}");
            Ok(())
        }
        Ok(DoctorInvocation::Run) => {
            use std::io::IsTerminal;
            if !std::io::stdin().is_terminal() {
                let root = Path::new(env!("CARGO_MANIFEST_DIR"));
                print!("{}", doctor_non_tty_error(root, 80));
                let _ = doctor_persist_startup_config();
                Ok(())
            } else {
                doctor_report()
            }
        }
        Err(error) => {
            eprintln!("{}", error.message());
            std::process::exit(1);
        }
    }
}

/// Legacy's Ink failure screen when `doctor` is launched with a non-TTY stdin.
///
/// Ink attempts `stdin.setRawMode(true)` from `use-input`, its error boundary
/// renders `ErrorOverview`, and the command still exits 0. This is not a health
/// report: in particular, replacing it with useful diagnostics would change the
/// measured wire contract. The stack paths and wrapping are derived from the
/// actual source-tree location and terminal width rather than baking in the
/// actual source-tree location rather than baking in the machine-specific
/// 1669-byte capture. The frame split points are measured from that capture;
/// the two short source frames remain sensitive to the caller's width.
fn doctor_non_tty_error(root: &Path, width: usize) -> String {
    let app = root.join("src/ink/components/App.tsx");
    let input = root.join("src/ink/hooks/use-input.ts");
    let reconciler = root.join("node_modules/react-reconciler/cjs/react-reconciler.development.js");
    let legacy_path = |path: &Path| path.display().to_string().replace('\\', "/");
    let message = "Raw mode is not supported on the current process.stdin, which Ink uses as input stream by default.\nRead about how to prevent this error on https://github.com/vadimdemedes/ink/#israwmodesupported";
    let frames = [
        (None, "Read about how to prevent this error on\nhttps://github.com/vadimdemedes/ink/#israwmodesupported".to_owned()),
        (Some("handleSetRawMode"), format!("{}:222:19", legacy_path(&app))),
        (Some("<anonymous>"), format!("{}:55:5", legacy_path(&input))),
        (Some("react_stack_bottom_frame"), format!("{}:17681:20", legacy_path(&reconciler))),
        (Some("runWithFiberInDEV"), format!("{}:2508:13", legacy_path(&reconciler))),
        (Some("commitHookEffectListMount"), format!("{}:10861:29", legacy_path(&reconciler))),
        (Some("commitHookLayoutEffects"), format!("{}:10825:11", legacy_path(&reconciler))),
        (Some("commitLayoutEffectOnFiber"), format!("{}:11490:13", legacy_path(&reconciler))),
        (Some("recursivelyTraverseLayoutEffects"), format!("{}:12653:11", legacy_path(&reconciler))),
        (Some("commitLayoutEffectOnFiber"), format!("{}:11705:11", legacy_path(&reconciler))),
        (Some("recursivelyTraverseLayoutEffects"), format!("{}:12653:11", legacy_path(&reconciler))),
    ];
    let mut body = String::new();
    for (index, line) in doctor_wrap_text(&format!("ERROR {message}"), width - 2)
        .into_iter()
        .enumerate()
    {
        body.push_str(if index == 0 { "  " } else { "       " });
        body.push_str(&line);
        body.push('\n');
    }
    body.push('\n');
    for (function, location) in frames {
        let Some(function) = function else {
            for (index, line) in doctor_wrap_text(&format!("- {location}"), width - 2)
                .into_iter()
                .enumerate()
            {
                body.push_str(if index == 0 { " " } else { "   " });
                body.push_str(&line);
                body.push('\n');
            }
            continue;
        };
        // `ErrorOverview` puts the dim `- `, bold function, and dim location in
        // three sibling Text nodes. Yoga gives the bold node its natural width;
        // the location wraps independently, so its continuation stays aligned
        // to the location's start rather than to the row's left edge.
        let layout = match function {
            "handleSetRawMode" => (" handleSetRawMode ", "", "", ""),
            "<anonymous>" => (" <anonymous> ", "", "", ""),
            "react_stack_bottom_frame" => (
                "react_stack_bottom ",
                "_frame",
                "node_modules/react-reconciler/cjs",
                "/react-reconciler.development.js:17681:20)",
            ),
            "runWithFiberInDEV" => (
                "runWithFiberIn ",
                "EV",
                "node_modules/react-reconciler/cjs/rea",
                "ct-reconciler.development.js:2508:13)",
            ),
            "commitHookEffectListMount" => (
                "commitHookEffectLis ",
                "Mount",
                "node_modules/react-reconciler/cj",
                "s/react-reconciler.development.js:10861:29)",
            ),
            "commitHookLayoutEffects" => (
                "commitHookLayoutE ",
                "fects",
                "node_modules/react-reconciler/cjs/",
                "react-reconciler.development.js:10825:11)",
            ),
            "commitLayoutEffectOnFiber" if location.ends_with(":11490:13") => (
                "commitLayoutEffectO ",
                "Fiber",
                "node_modules/react-reconciler/cj",
                "s/react-reconciler.development.js:11490:13)",
            ),
            "commitLayoutEffectOnFiber" => (
                "commitLayoutEffectO ",
                "Fiber",
                "node_modules/react-reconciler/cj",
                "s/react-reconciler.development.js:11705:11)",
            ),
            _ => (
                "recursivelyTraverseLay ",
                "utEffects",
                "node_modules/react-reconciler",
                "/cjs/react-reconciler.development.js:12653:11)",
            ),
        };
        let (visible_function, function_tail, path_head, path_tail) = layout;
        if function_tail.is_empty() {
            body.push_str(" -");
            body.push_str(visible_function);
            body.push('(');
            body.push_str(&location);
            body.push_str(")\n");
            continue;
        }
        let root_text = root.display().to_string().replace('\\', "/");
        let source_prefix = root_text.strip_suffix('/').unwrap_or(&root_text);
        body.push_str(" -");
        body.push_str(visible_function);
        body.push('(');
        body.push_str(source_prefix);
        body.push('/');
        body.push_str(path_head);
        body.push('\n');
        body.push_str("  ");
        body.push_str(function_tail);
        let continuation_column: usize = match function {
            "react_stack_bottom_frame" => 20,
            "runWithFiberInDEV" => 16,
            "commitHookEffectListMount" | "commitLayoutEffectOnFiber" => 21,
            "commitHookLayoutEffects" => 19,
            _ => 24,
        };
        body.push_str(&" ".repeat(continuation_column.saturating_sub(function_tail.len() + 2)));
        body.push_str(path_tail);
        body.push('\n');
    }
    format!("\u{1b}[?2026h\n{body}\u{1b}[?2026l\u{1b}[?2026h\n\u{1b}[?2026l")
}

/// Ink's non-TTY fallback has an 80-column stdout. Long stack frames wrap at a
/// word when possible; React's minified generated names are hard-split at the
/// available cell boundary. Continuation indentation is supplied by the caller.
fn doctor_wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for logical in text.split('\n') {
        let mut rest = logical;
        while rest.chars().count() > width {
            let hard: String = rest.chars().take(width).collect();
            let split = hard.rfind(' ').map_or(hard.len(), |space| space + 1);
            let (line, tail) = rest.split_at(split);
            lines.push(line.trim_end().to_owned());
            rest = tail;
        }
        lines.push(rest.to_owned());
    }
    lines
}




































































 

fn doctor_persist_startup_config() -> Result<()> {
    let paths = crate::config::SettingsPaths::resolve()?;
    let file = paths.legacy_global_config_file();
    let backup = paths.backup_dir();
    let defaults = crate::config::default_global_config();
    crate::config::update_global_config(&file, &defaults, Some(&backup), |config| {
        crate::config::get_or_create_user_id(config, &[]);
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        crate::config::record_first_start_time(config, &now);
        let startups = config
            .get("numStartups")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        config["numStartups"] = serde_json::Value::from(startups.saturating_add(1));
        config["shiftEnterKeyBindingInstalled"] = serde_json::Value::Bool(true);
        config["fallbackAvailableWarning"] = serde_json::Value::Bool(true);
        config["installMethod"] = serde_json::Value::String("unknown".to_owned());
        Ok(())
    })
}

/// The facts legacy's `Doctor` screen shows, as plain text.
///
/// Every line names a fact `getDoctorDiagnostic` really computes; the ones this
/// build cannot compute are printed as an explicit `unavailable (...)` line
/// carrying the reason, never omitted and never faked. The named-bail style is
/// this project's own — see `voice_text`'s gap note and
/// `commands::sandbox_unsupported_platform_message`.
pub fn doctor_report() -> Result<()> {
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".to_owned());
    let paths = crate::config::SettingsPaths::resolve();
    let config_dir = paths
        .as_ref()
        .map(|paths| paths.codeness_home.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".to_owned());
    let legacy_home = paths
        .as_ref()
        .map(|paths| paths.legacy_home.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".to_owned());

    // `paths` is a `Result`; keep the borrow so the helpers below cannot move it
    // and every line reports the same resolved path set.
    let resolved_paths = paths.as_ref().ok();
    let data_dir = crate::bootstrap::LifecyclePaths::resolve()
        .map(|paths| paths.data_dir.display().to_string())
        .unwrap_or_else(|_| "<unavailable>".to_owned());

    println!("CodeNess doctor: Rust CLI core is available.");
    println!("core: available");
    println!("Diagnostics");
    // `Doctor.tsx:275` — `Currently running: {installationType} ({version})`.
    println!(
        "\u{2514} Currently running: {} ({})",
        installation_type(),
        crate::bootstrap::legacy_version()
    );
    println!("\u{2514} Path: {}", installation_path());
    println!(
        "\u{2514} Invoked: {}",
        std::env::current_exe()
            .map_or_else(|_| "unknown".to_owned(), |path| path.display().to_string())
    );
    println!(
        "\u{2514} Config install method: {}",
        config_install_method(resolved_paths)
    );
    // Plain spellings, deliberately: these two lines echo the run's own paths, and
    // keeping `working directory: ` / `config directory: ` EXACTLY as the previous
    // report spelled them means `tests/doctor_settings_errors_fixture.rs`'s
    // path-normalisation still applies to them without that fixture being edited.
    // The data directory and the legacy config home ride on the second line for the
    // same reason — a third and fourth path line would have escaped the
    // normalisation and failed the "a refusal changes nothing on stdout" pin for a
    // purely cosmetic reason.
    println!("working directory: {cwd}");
    println!("config directory: {config_dir} (data: {data_dir}, legacy: {legacy_home})");
    // `Doctor.tsx:314-315` — `Search: {OK|Not working} ({mode})`, where the mode
    // vocabulary is legacy's own: `embedded` -> "bundled", `builtin` ->
    // "vendor", else `systemPath` or "system" (`src/utils/ripgrep.ts:31-66`).
    let (rg_working, rg_label) = ripgrep_status();
    println!(
        "\u{2514} Search: {} ({})",
        if rg_working { "OK" } else { "Not working" },
        rg_label
    );
    // The mode word above is legacy's and stays byte-identical, but it names an
    // ARM, not a file: `vendor` reads the same whether the tree sits beside the
    // binary or under the manifest anchor, and `rg` reads the same whichever
    // `PATH` entry answers. This row names the command `Grep`/`Glob` would
    // actually spawn, and repeats `ripgrep_not_found`'s both-locations sentence
    // when there is none, so a broken host can see why the tools are missing.
    // Same section, same `└` idiom — no existing line moves.
    println!("\u{2514} Search binary: {}", process_ripgrep_binary_row());
    println!(
        "\u{2514} Provider credentials: anthropic={}, openai={}, codeness={}, oauth_bearer={}",
        credential_state(&["ANTHROPIC_API_KEY"]),
        credential_state(&["OPENAI_API_KEY"]),
        credential_state(&["CODENESS_API_KEY"]),
        credential_state(&["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"]),
    );

    // The settings chain is loaded once here for the health sections below.
    // `load_settings_with_errors` is the same call every consumer uses; its
    // `.errors` half is deliberately NOT printed here — `doctor_report` already
    // reaches `report_sandbox_settings_refusals` through the sandbox settings
    // read, and `tests/doctor_settings_errors_fixture.rs` pins that refusal news
    // is stderr-only. Only `.settings` feeds the measured rows, which therefore
    // stay identical whether or not a document was refused.
    let enabled_sources = crate::config::enabled_setting_sources();
    let policy = resolved_paths
        .map(crate::config::local_policy_sources)
        .unwrap_or_default();
    let merged = resolved_paths
        .map(|paths| {
            crate::config::load_settings_with_errors(paths, &enabled_sources, &policy, None)
                .settings
        })
        .unwrap_or_else(|| serde_json::json!({}));

    println!("Configuration");
    println!(
        "\u{2514} Setting sources: {}",
        setting_sources_line(&enabled_sources)
    );

    // Legacy's Doctor screen renders `unreachableRulesWarning`
    // (`src/screens/Doctor.tsx:465-467`) from `checkUnreachableRules`
    // (`src/utils/doctorContextWarnings.ts:211-238`). There the input is the
    // live session context; a one-shot `codeness doctor` has no session, so the
    // per-source settings chain — the same fold startup performs — is the
    // equivalent input. `cliArg`/`session` rules are therefore absent. The
    // section prints only when something is shadowed, matching the React
    // conditional.
    let sandbox_host = SandboxHost::detect();
    let sandbox_views = resolved_paths.map(SandboxSettingsViews::read);
    // `checkUnreachableRules` passes `SandboxManager.isSandboxingEnabled() &&
    // isAutoAllowBashIfSandboxedEnabled()`; both predicates already back the
    // `/sandbox` status line.
    let sandbox_auto_allow = sandbox_views.as_ref().is_some_and(|views| {
        sandbox_is_effectively_enabled(views, &sandbox_host) && sandbox_auto_allow_enabled(views)
    });
    let unreachable = unreachable_permission_rules_lines(
        resolved_paths,
        &enabled_sources,
        &policy,
        sandbox_auto_allow,
    );
    if let Some((header, details)) = unreachable.split_first() {
        println!("Unreachable permission rules");
        println!("\u{2514} {header}");
        for detail in details {
            println!("  {detail}");
        }
    }

    println!("Installation health");
    for line in installation_health_lines(resolved_paths, &merged) {
        println!("\u{2514} {line}");
    }

    println!("Memory");
    for line in memory_health_lines(resolved_paths, &merged, &enabled_sources) {
        println!("\u{2514} {line}");
    }

    // `getDoctorDiagnostic` reads the same shell alias facts
    // (`doctorDiagnostic.ts:457-458`) for its "Local installation not
    // accessible" warning: the first `alias claude=…`, whether its target
    // exists, and whether the installer's own alias is still in a startup file.
    let shell_paths =
        crate::tools::shell_tools::shell_config::shell_config_paths_from_environment();
    if let Some(shell_paths) = shell_paths
        && let Some(home) = crate::config::home_dir()
    {
        let installer =
            crate::tools::shell_tools::shell_config::local_claude_path_from_environment();
        println!("Shell alias");
        for line in crate::tools::shell_tools::shell_config::alias_report_lines(
            &shell_paths,
            &home,
            installer.as_deref(),
        ) {
            println!("\u{2514} {line}");
        }
    }

    println!("Updates");
    println!(
        "\u{2514} Auto-updates: {}",
        auto_update_state(resolved_paths)
    );
    println!(
        "\u{2514} Auto-update channel: {}",
        resolved_paths
            .and_then(|paths| {
                crate::config::load_settings_with_errors(
                    &paths,
                    &crate::config::enabled_setting_sources(),
                    &crate::config::PolicySources::default(),
                    None,
                )
                .settings
                .get("autoUpdatesChannel")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            })
            .unwrap_or_else(|| "latest".to_owned())
    );
    // Named-unavailable, not omitted. `getNpmDistTags`/`getGcsDistTags`
    // (`src/utils/autoUpdater.ts`) fetch GCS/npm over the network; this build has
    // no auto-updater transport at all.
    println!(
        "\u{2514} Dist tags: unavailable (no auto-updater transport in this build; legacy \
         fetches GCS/npm dist tags over the network)"
    );
    // Named-unavailable. `Doctor.tsx:200-210` lists version locks only when
    // `isPidBasedLockingEnabled()`, whose GrowthBook gate
    // (`tengu_pid_based_version_locking`) this build never queries.
    match version_lock_summary() {
        Some(summary) => println!("\u{2514} Version locks: {summary}"),
        None => println!(
            "\u{2514} Version locks: unavailable (PID-based version locking is not enabled; \
             its GrowthBook gate is never queried in this build)"
        ),
    }

    // The sandbox section is unchanged: it is legacy's own `SandboxDoctorSection`
    // (`src/components/sandbox/SandboxDoctorSection.tsx:5-39`) and the shell that
    // exits early on an unsupported platform.
    let sandbox_enabled = sandbox_views
        .as_ref()
        .map(|views| {
            report_sandbox_settings_refusals(views);
            crate::sandbox::js_truthy(&crate::sandbox::get_sandbox_enabled_setting(&views.merged))
        })
        .unwrap_or(false);
    if let Some(section) = sandbox_doctor_section(
        sandbox_host.supported_platform,
        sandbox_enabled,
        &sandbox_host.dependency_check,
    ) {
        print!("{section}");
    }
    Ok(())
}

/// `checkUnreachableRules` (`src/utils/doctorContextWarnings.ts:211-238`) as
/// the lines the Doctor screen renders (`src/screens/Doctor.tsx:465-467`):
/// the count sentence, then one `<rule>: <reason>` / `  Fix: <fix>` pair per
/// shadowed allow rule.
///
/// Empty when nothing is shadowed, so the caller prints no section — the
/// React render is conditional on the warning object too.
///
/// Legacy reads the live `ToolPermissionContext`, which carries `cliArg` and
/// session rules; a one-shot `codeness doctor` has no session, so the enabled
/// settings documents are the input. [`crate::permissions::permission_rules_for_sources`]
/// is the same fold startup applies (including the
/// `allowManagedPermissionRulesOnly` short-circuit), and it keeps the source
/// label that `detect_unreachable_rules` puts in `reason` and `fix`.
fn unreachable_permission_rules_lines(
    paths: Option<&crate::config::SettingsPaths>,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
    sandbox_auto_allow_enabled: bool,
) -> Vec<String> {
    let Some(paths) = paths else {
        return Vec::new();
    };
    let sources: Vec<(crate::permissions::PermissionRuleSource, serde_json::Value)> = enabled
        .iter()
        .filter_map(|source| {
            crate::config::settings_for_source(paths, *source, policy).map(|settings| {
                (
                    crate::permissions::PermissionRuleSource::from(*source),
                    settings,
                )
            })
        })
        .collect();
    let rules = crate::permissions::permission_rules_for_sources(&sources);
    let unreachable =
        crate::permissions::detect_unreachable_rules(&rules, sandbox_auto_allow_enabled);
    if unreachable.is_empty() {
        return Vec::new();
    }
    let noun = if unreachable.len() == 1 {
        "unreachable permission rule"
    } else {
        "unreachable permission rules"
    };
    let mut lines = Vec::with_capacity(1 + unreachable.len() * 2);
    lines.push(format!("{} {noun} detected", unreachable.len()));
    for rule in &unreachable {
        lines.push(format!("{}: {}", rule.rule.rule, rule.reason));
        lines.push(format!("  Fix: {}", rule.fix));
    }
    lines
}












































































 

/// `MAX_MEMORY_CHARACTER_COUNT` (`src/utils/claudemd.ts:92`). Legacy measures
/// JavaScript `String.length`; [`crate::session_memory::utf16_len`] is the same
/// unit, so astral characters do not shift the threshold.
const MAX_MEMORY_CHARACTER_COUNT: usize = 40_000;

/// The `Setting sources` row legacy's Status pane renders
/// (`src/utils/status.tsx:133-175`), reduced to the selection this process
/// actually has enabled. Legacy filters the list to sources whose document
/// loaded; that filter is omitted on purpose — the settings chain's refusals
/// are already reported on stderr, and `tests/doctor_settings_errors_fixture.rs`
/// pins that a refused document changes no stdout line.
fn setting_sources_line(enabled: &[crate::config::SettingSource]) -> String {
    if enabled.is_empty() {
        return "none enabled".to_owned();
    }
    enabled
        .iter()
        .map(|source| source.display_name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `detectConfigurationIssues`' config-mismatch arm
/// (`src/utils/doctorDiagnostic.ts:441-454`): a native run whose
/// `config.installMethod` says something else warns; an unset value is reported
/// as unset rather than as a mismatch, because this binary was not necessarily
/// installed by `codeness install`.
fn install_method_consistency(installation_type: &str, config_method: &str) -> String {
    if installation_type != "native (Rust CLI)" {
        return format!(
            "not checked (running {installation_type}; legacy's mismatch check is for native installs)"
        );
    }
    match config_method {
        "native" => "ok (config install method: native)".to_owned(),
        "not set" => "not set (run `codeness install` to record it)".to_owned(),
        method => format!(
            "mismatch: config install method is '{method}', running {installation_type}; \
             run `codeness install` to update it"
        ),
    }
}

/// Installation-health facts legacy renders from `getDoctorDiagnostic`
/// (`src/screens/Doctor.tsx:330-360`) and `buildInstallationHealthDiagnostics`
/// (`src/utils/status.tsx:179-198`), each derived from state this process can
/// read.
///
/// The two producers this build genuinely does not have are named, never
/// omitted and never asserted healthy:
/// * `checkInstall()` is ported (`native_installer::check_install`) and runs
///   where legacy runs it — `codeness install` after the copy
///   (`src/commands/install.tsx:133`) — but legacy's *doctor diagnostic* never
///   calls it either (`getDoctorDiagnostic`, `doctorDiagnostic.ts`), and
///   `detectMultipleInstallations()` has no Rust port, so this row stays
///   `not probed here`.
/// * Live MCP connection state belongs to the interactive loop's
///   `ToolRegistry`; the CLI doctor process has no registry, so it reports the
///   configured set and says the connection half is not probed.
fn installation_health_lines(
    paths: Option<&crate::config::SettingsPaths>,
    merged: &serde_json::Value,
) -> Vec<String> {
    let Some(paths) = paths else {
        return vec!["not probed here (the settings path set did not resolve)".to_owned()];
    };
    let installation_type = installation_type();
    let config_method = config_install_method(Some(paths));
    let consistency = if crate::config::env_truthy("DISABLE_INSTALLATION_CHECKS") {
        "not checked (DISABLE_INSTALLATION_CHECKS is set)".to_owned()
    } else {
        install_method_consistency(installation_type, &config_method)
    };
    let mut lines = vec![
        format!("Install method: {consistency}"),
        format!(
            "Update permissions: {}",
            if installation_type == "native (Rust CLI)" {
                "not applicable (native Rust binary; legacy checks npm-global installs)".to_owned()
            } else {
                format!(
                    "not probed here (legacy checks npm-global installs; this run is \
                     {installation_type})"
                )
            }
        ),
        "Install check: not probed here (legacy's doctor diagnostic never runs checkInstall; \
         the Status screen and the startup notification do, and `codeness install` now runs it)"
            .to_owned(),
    ];

    // The same three roots `/reload-plugins` searches
    // (`commands.rs::plugin_search_directories`): the two project scopes and the
    // user scope, in legacy precedence order.
    let roots = [
        paths.cwd.join(".codeness/plugins"),
        paths.cwd.join(".claude/plugins"),
        paths.codeness_home.join("plugins"),
    ];
    let existing_roots = roots.iter().filter(|root| root.is_dir()).count();
    let report = crate::plugins::discover(&roots);
    let errors = report
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == crate::plugins::PluginDiagnosticSeverity::Error)
        .count();
    let warnings = report.diagnostics.len().saturating_sub(errors);
    let mut plugins = format!(
        "Plugins: {} loaded; {existing_roots} of {} search root(s) exist; {errors} error(s), \
         {warnings} warning(s)",
        report.plugins.len(),
        roots.len()
    );
    if let Some(first) = report.diagnostics.first() {
        plugins.push_str(&format!(
            "; first: {}: {}",
            first.path.display(),
            first.message
        ));
    }
    lines.push(plugins);
    let gates = crate::mcp::startup_mcp_gates(None);
    lines.push(mcp_health_line_with_gates(paths, merged, &report, &gates));
    lines
}

/// Configured MCP servers plus every MCP config document this process can read.
///
/// Counts come from [`crate::mcp::discover_startup_servers`] — the same call the
/// startup path makes, including the legacy user/local scopes in the global
/// config document and the same enterprise/plugin-only gates — plus each
/// plugin's `load_plugin_mcp_servers`, never from a connection: the
/// live [`crate::mcp::McpRegistry`] is owned by the session loop, which the
/// standalone doctor verb does not construct. A failed-to-start server is
/// therefore not reported as available *or* as failed — the line says the
/// connection state was not probed.
fn mcp_health_line_with_gates(
    paths: &crate::config::SettingsPaths,
    merged: &serde_json::Value,
    plugin_report: &crate::plugins::DiscoveryReport,
    gates: &crate::mcp::McpGates,
) -> String {
    use crate::mcp::McpSourceKind;

    // The file lists below feed only the config-error suffix; the count itself
    // comes from startup discovery so it cannot drift from what really starts.
    let mut extra_files = Vec::new();
    if crate::mcp::mcp_source_allowed(McpSourceKind::User, gates) {
        extra_files.push(paths.codeness_home.join("mcp.json"));
        extra_files.extend(crate::mcp::startup_dynamic_mcp_config_files());
    }
    let project_files = if crate::mcp::mcp_source_allowed(McpSourceKind::Project, gates) {
        crate::mcp::project_mcp_config_files(&paths.cwd)
    } else {
        Vec::new()
    };

    // The startup count must be the startup SET, not a file-only subset:
    // `discover_startup_servers` reads the legacy user and local scopes from the
    // global config document and admits every source in legacy's precedence
    // order, with the same enterprise/plugin-only gates and name dedup the
    // session loop uses. `manual_names` is empty because `doctor` accepts no
    // `--mcp-config` and owns no pre-registered registry.
    let approval = crate::mcp::ProjectMcpApproval::from_settings(merged);
    let mut entries = crate::mcp::discover_startup_servers(&paths.cwd, &approval, &[], gates);
    let startup_count = entries.len();

    let mut config_errors = Vec::new();
    for path in project_files.iter().chain(extra_files.iter()) {
        if !path.is_file() {
            continue;
        }
        if let Err(error) = crate::mcp::load_server_configs(path) {
            config_errors.push(format!("{}: {error}", path.display()));
        }
    }

    let mut plugin_servers = 0usize;
    let mut plugin_errors = 0usize;
    if crate::mcp::mcp_source_allowed(McpSourceKind::Plugin, gates) {
        for plugin in &plugin_report.plugins {
            match crate::plugins::load_plugin_mcp_servers(plugin) {
                Ok(found) => {
                    plugin_servers += found.len();
                    entries.extend(found);
                }
                Err(_) => plugin_errors += 1,
            }
        }
    }

    let gated = crate::mcp::gate_mcp_servers(&entries, gates);
    let configured = entries.len();
    let mut line = format!(
        "MCP servers: {configured} configured ({startup_count} startup config + {plugin_servers} \
         plugin; {} allowed by name/policy, {} disabled, {} blocked); live connection state not \
         probed here (doctor has no session registry)",
        gated.allowed.len(),
        gated.disabled.len(),
        gated.blocked.len()
    );
    if !config_errors.is_empty() {
        line.push_str(&format!(
            "; {} config error(s): {}",
            config_errors.len(),
            config_errors[0]
        ));
    }
    if plugin_errors > 0 {
        line.push_str(&format!(
            "; {plugin_errors} plugin MCP declaration(s) failed to load"
        ));
    }
    line
}

/// Memory/instruction health: the eager files `getMemoryFiles` would inject,
/// the >40k warning `getLargeMemoryFiles` produces
/// (`src/utils/claudemd.ts:1132-1134`, `doctorContextWarnings.ts:38-55`), the
/// auto-memory entrypoint (`memdir/paths.ts`), and the live session's memory
/// summary when a slash dispatch installed one.
fn memory_health_lines(
    paths: Option<&crate::config::SettingsPaths>,
    merged: &serde_json::Value,
    enabled: &[crate::config::SettingSource],
) -> Vec<String> {
    let Some(paths) = paths else {
        return vec!["not probed here (the settings path set did not resolve)".to_owned()];
    };
    let files = crate::agents::load_memory_files(paths, enabled);
    let count =
        |kind: crate::config::MemoryType| files.iter().filter(|file| file.kind == kind).count();
    let mut lines = vec![format!(
        "Instructions: {} eager file(s) loaded (project {}, user {}, local {}, managed {})",
        files.len(),
        count(crate::config::MemoryType::Project),
        count(crate::config::MemoryType::User),
        count(crate::config::MemoryType::Local),
        count(crate::config::MemoryType::Managed),
    )];
    let mut large: Vec<(&std::path::Path, usize)> = files
        .iter()
        .filter_map(|file| {
            let chars = crate::session_memory::utf16_len(&file.content);
            (chars > MAX_MEMORY_CHARACTER_COUNT).then_some((file.path.as_path(), chars))
        })
        .collect();
    large.sort_by(|left, right| right.1.cmp(&left.1));
    if large.is_empty() {
        lines.push(format!(
            "Large instruction files: none (threshold {MAX_MEMORY_CHARACTER_COUNT} chars)"
        ));
    } else {
        let rendered = large
            .iter()
            .map(|(path, chars)| format!("{} ({chars} chars)", path.display()))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "Large instruction files: {} over {MAX_MEMORY_CHARACTER_COUNT} chars: {rendered}",
            large.len()
        ));
    }

    // Read-only auto-memory probe: resolve the same directories
    // `prompt_memory::load` uses, then read `MEMORY.md`. `load` itself would
    // create the write directory, which a diagnostic command must not do.
    let environment = crate::prompt_memory::MemoryEnvironment {
        disable_auto_memory: std::env::var("CLAUDE_CODE_DISABLE_AUTO_MEMORY").ok(),
        simple: std::env::var("CLAUDE_CODE_SIMPLE").ok(),
        remote: std::env::var("CLAUDE_CODE_REMOTE").ok(),
        remote_memory_dir: std::env::var("CLAUDE_CODE_REMOTE_MEMORY_DIR").ok(),
        path_override: std::env::var("CLAUDE_COWORK_MEMORY_PATH_OVERRIDE").ok(),
        extra_guidelines: std::env::var("CLAUDE_COWORK_MEMORY_EXTRA_GUIDELINES").ok(),
    };
    if crate::prompt_memory::is_auto_memory_enabled(&environment, merged) {
        let directory = crate::prompt_memory::resolve_memory_directories(
            paths,
            &environment,
            crate::config::home_dir().as_deref(),
            &crate::config::local_policy_sources(paths),
        );
        let index = [
            directory.source.join(crate::prompt_memory::ENTRYPOINT_NAME),
            directory.write.join(crate::prompt_memory::ENTRYPOINT_NAME),
        ]
        .into_iter()
        .find_map(|path| std::fs::read_to_string(path).ok());
        match index {
            Some(content) => lines.push(format!(
                "Auto memory: enabled (MEMORY.md index present, {} chars)",
                crate::session_memory::utf16_len(&content)
            )),
            None => lines.push("Auto memory: enabled (no MEMORY.md index yet)".to_owned()),
        }
    } else {
        lines.push(
            "Auto memory: disabled (CLAUDE_CODE_DISABLE_AUTO_MEMORY, CLAUDE_CODE_SIMPLE, \
             or settings autoMemoryEnabled=false)"
                .to_owned(),
        );
    }
    lines.push(session_memory_health_line(paths));
    lines
}

/// The live session's summary state, when this process has one.
///
/// `slash_session_id` is installed by the interactive loop
/// (`main.rs:1867`), so `/doctor` reports the conversation it is actually in.
/// The standalone `codeness doctor` verb has no session and says so instead of
/// reading the disk-latest session and presenting it as current.
fn session_memory_health_line(paths: &crate::config::SettingsPaths) -> String {
    let Some(session_id) = slash_session_id() else {
        return "Session memory: not probed here (no live session id in this process; \
                interactive /doctor reports it)"
            .to_owned();
    };
    match crate::session_memory::read_session_memory_content(&paths.cwd, &session_id) {
        Ok(Some(content)) => {
            let template =
                crate::session_memory::load_session_memory_template(&paths.codeness_home);
            if crate::session_memory::is_session_memory_empty(&content, &template) {
                "Session memory: initialized (summary is still the empty template)".to_owned()
            } else {
                format!(
                    "Session memory: initialized ({} chars in summary.md)",
                    crate::session_memory::utf16_len(&content)
                )
            }
        }
        Ok(None) => {
            format!("Session memory: not initialized (no summary.md for session {session_id})")
        }
        Err(error) => format!("Session memory: unreadable ({error})"),
    }
}

/// `getCurrentInstallationType` (`src/utils/doctorDiagnostic.ts:94-147`) for
/// this binary's shape.
///
/// The legacy function distinguishes npm-global / npm-local / native /
/// package-manager / development / unknown by inspecting `process.argv[1]`,
/// `process.execPath`, `NODE_ENV`, the bundled-mode flag and stat of a handful
/// of home-relative paths. A Rust binary is not launched through `node`, so
/// those inputs do not exist. The two inputs that DO survive are probed here:
/// `NODE_ENV=development` and the package-manager path patterns
/// (`native_installer::get_package_manager`), and a bare executable outside any
/// package-manager install reports `native (Rust CLI)` rather than claiming a
/// legacy type it cannot measure.
fn installation_type() -> &'static str {
    if std::env::var("NODE_ENV").as_deref() == Ok("development") {
        return "development";
    }
    let exec_path = std::env::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let platform = crate::native_installer::Platform::from_str(crate::mcp::current_platform());
    let os_release = crate::native_installer::read_os_release(std::path::Path::new(
        crate::native_installer::DEFAULT_OS_RELEASE_PATH,
    ));
    let runner = crate::native_installer::RealCommandRunner;
    let log = |_: &str| {};
    let env = crate::native_installer::DetectionEnv {
        platform,
        exec_path,
        os_release,
        runner: &runner,
        log: &log,
    };
    match crate::native_installer::get_package_manager(&env) {
        crate::native_installer::PackageManager::Unknown => "native (Rust CLI)",
        _ => "package-manager",
    }
}

/// `getInstallationPath` (`doctorDiagnostic.ts:150-188`) — for a compiled binary
/// both legacy arms land on the executable itself.
fn installation_path() -> String {
    match std::env::current_exe() {
        Ok(path) => std::fs::canonicalize(&path)
            .unwrap_or(path)
            .display()
            .to_string(),
        Err(_) => "unknown".to_owned(),
    }
}

/// `ripgrepStatus` as the Doctor screen reads it
/// (`src/screens/Doctor.tsx:314-315` over `src/utils/ripgrep.ts:535-546`).
///
/// The STATUS is measured — the same test legacy runs, `rg --version` exiting 0
/// with stdout beginning `ripgrep ` (`ripgrep.ts:591-592`) — not assumed, and it
/// is measured against the command the RESOLVER picked, so a working vendored
/// binary reads OK even on a machine with no `rg` on `PATH`.
///
/// The MODE vocabulary is legacy's own (`Doctor.tsx:315`): `builtin` →
/// `vendor`, `system` → the system command legacy carries (the bare `rg`, or
/// this build's `CODENESS_RIPGREP_PATH`), else `system`. Before this lane the
/// function only ever probed `PATH`, so a machine with the vendored tree but no
/// system binary reported "Not working" while the tree shipped a working `rg`.
/// Resolution itself lives in [`crate::ripgrep`]; see that module for the
/// measured chain and why the vendored binary is looked up beside the executable.
fn ripgrep_status() -> (bool, String) {
    crate::ripgrep::status()
}

/// The `Search binary:` row: the file `Grep`/`Glob` would actually spawn.
///
/// Legacy's `/doctor` prints the mode word only (`ripgrep.ts:31-66`), so the
/// `Search:` row keeps exactly that vocabulary; this row adds what the mode word
/// cannot say, because `vendor` and `rg` both name an arm rather than a file. It
/// resolves through the same [`crate::ripgrep::resolve`] the tools use, so the
/// report and a failing `Grep` cannot name different binaries.
///
/// The availability probe is [`crate::ripgrep::command_exists`] — the same one
/// `/sandbox`'s `checkDependencies` and the tools' pre-spawn check use
/// (`rust/tools/search_tools.rs:232-241`). When it fails the row is
/// [`ripgrep_missing_text`], which is `ripgrep_not_found`'s sentence: both
/// locations the resolver consults, and the arm it chose.
///
/// The environment is injected so every arm is testable without mutating the
/// process environment or executing `rg`.
fn ripgrep_binary_row(env: &crate::ripgrep::Environment<'_>) -> String {
    let config = crate::ripgrep::resolve(env);
    if !crate::ripgrep::command_exists(&config, env) {
        return ripgrep_missing_text(&config);
    }
    // `Config` keeps no provenance for the `system` arm (legacy has no override
    // to lose), so the override is recognised by the trimmed environment value
    // `resolve` consumed: it is the only way an absolute `system` command can
    // arise, and a bare override still reports as the override it was.
    let override_path = env
        .path_override
        .map(str::trim)
        .filter(|path| !path.is_empty());
    match config.mode {
        crate::ripgrep::Mode::Builtin => format!("{} (vendored)", config.command),
        crate::ripgrep::Mode::System if override_path == Some(config.command.as_str()) => {
            format!("{} (CODENESS_RIPGREP_PATH)", config.command)
        }
        // The bare name is what gets spawned (legacy's PATH-hijack guard,
        // `ripgrep.ts:40-42`), so it leads; the file `PATH` resolves it to is the
        // part a user cannot otherwise see.
        crate::ripgrep::Mode::System => match crate::ripgrep::which(&config.command, env) {
            Some(path) => format!("rg (PATH: {})", path.display()),
            // Unreachable while `command_exists` and `which` agree; reported
            // rather than panicked, as the row must never take `/doctor` down.
            None => format!("{} (PATH)", config.command),
        },
    }
}

/// [`ripgrep_binary_row`] against this process's environment — the inputs
/// [`crate::ripgrep::config`] memoizes, read fresh because the row is printed
/// once and the report is one process.
fn process_ripgrep_binary_row() -> String {
    let exe = std::env::current_exe().ok();
    let path_override = std::env::var("CODENESS_RIPGREP_PATH").ok();
    let use_builtin = std::env::var("USE_BUILTIN_RIPGREP").ok();
    let path_var = std::env::var_os("PATH");
    let pathext = std::env::var("PATHEXT").ok();
    ripgrep_binary_row(&crate::ripgrep::Environment {
        path_override: path_override.as_deref(),
        use_builtin: use_builtin.as_deref(),
        exe: exe.as_deref(),
        path_var: path_var.as_deref(),
        pathext: pathext.as_deref(),
        manifest_dir: Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))),
    })
}

/// `ripgrep_not_found`'s sentence (`rust/tools/search_tools.rs:218-224`), kept
/// byte-identical so a host with no `rg` anywhere reads the same news from
/// `/doctor` and from a `Grep` result.
///
/// The wording lives in that sibling module, which this lane does not own;
/// `doctor_ripgrep_row_tests::the_missing_text_matches_the_tool_s_own_wording`
/// reads that source at compile time and fails if either side moves, and
/// hoisting both into [`crate::ripgrep`] is the follow-up that would remove the
/// duplication outright.
fn ripgrep_missing_text(config: &crate::ripgrep::Config) -> String {
    format!(
        "ripgrep (rg) not found: looked for the vendored binary at {}, then `rg` on PATH; \
         the resolver chose `{}`. Install ripgrep or set CODENESS_RIPGREP_PATH.",
        ripgrep_vendored_location_text(),
        config.command
    )
}

/// `vendored_location_text` (`rust/tools/search_tools.rs:199-211`): the in-tree
/// layout legacy resolves (`ripgrep.ts:58-64`) and the beside-the-binary layout
/// [`crate::ripgrep::vendored`] walks first.
fn ripgrep_vendored_location_text() -> String {
    let file = if cfg!(windows) { "rg.exe" } else { "rg" };
    match crate::ripgrep::platform_tag() {
        Some(tag) => format!(
            "`src/utils/vendor/ripgrep/{tag}/{file}` (or `vendor/ripgrep/{tag}/{file}` beside the executable)"
        ),
        None => format!(
            "`src/utils/vendor/ripgrep/<arch>-<platform>/{file}` (no vendored directory ships for {}-{})",
            std::env::consts::ARCH,
            std::env::consts::OS
        ),
    }
}








































































































































































































































 

/// `configured`/`missing` for a credential family: the FIRST non-empty variable
/// in the list decides. Legacy reports presence, never the secret
/// (`Doctor.tsx` prints nothing secret), so neither does this.
fn credential_state(names: &[&str]) -> &'static str {
    if names.iter().any(|name| {
        std::env::var_os(name).is_some_and(|value| !value.to_string_lossy().trim().is_empty())
    }) {
        "configured"
    } else {
        "missing"
    }
}

/// `configInstallMethod` (`doctorDiagnostic.ts:601-603`, `:576`):
/// `config.installMethod || 'not set'`, read from the merged global config. The
/// Rust equivalent of `getGlobalConfig()` here is the native `config.json`
/// document, which is where `installMethod` is written
/// (`config.rs:5581`, `:5927-5928`).
fn config_install_method(paths: Option<&crate::config::SettingsPaths>) -> String {
    let document = paths
        .as_ref()
        .map(|paths| {
            crate::config::read_config_document_or_default(
                &paths.native_config_file(),
                &paths.backup_dir(),
            )
        })
        .unwrap_or(serde_json::Value::Null);
    document
        .get("installMethod")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("not set")
        .to_owned()
}

/// `autoUpdates` (`doctorDiagnostic.ts:605-611`) over
/// `getAutoUpdaterDisabledReason`, which IS ported (`config.rs:6203`).
fn auto_update_state(paths: Option<&crate::config::SettingsPaths>) -> String {
    let config = paths
        .map(|paths| {
            crate::config::read_config_document_or_default(
                &paths.native_config_file(),
                &paths.backup_dir(),
            )
        })
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let lookup = |name: &str| std::env::var(name).ok();
    match crate::config::get_auto_updater_disabled_reason(lookup, &config) {
        Some(reason) => format!(
            "disabled ({})",
            crate::config::format_auto_updater_disabled_reason(&reason)
        ),
        None => "enabled".to_owned(),
    }
}

/// The version-lock listing `Doctor.tsx:200-210,435-444` renders.
///
/// `None` is "the feature is off in this build", which is a named-unavailable
/// line at the call site — never an empty list, which would read as "no locks".
fn version_lock_summary() -> Option<String> {
    let enabled = std::env::var("ENABLE_PID_BASED_VERSION_LOCKING").ok();
    // The GrowthBook value is the fallthrough and is never fetched here; the env
    // variable is the explicit override, exactly as `pidLock.ts:35-49` reads it.
    if !crate::native_installer::is_pid_based_locking_enabled(enabled.as_deref(), false) {
        return None;
    }
    let home = crate::config::home_dir()?;
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("state"));
    let locks_dir = state_home.join("claude").join("locks");
    let probe = crate::native_installer::SystemProcessProbe;
    let log_error = |_: &str| {};
    let locks = crate::native_installer::get_all_lock_info(&locks_dir, &probe, &log_error);
    if locks.is_empty() {
        return Some(format!("no active locks ({})", locks_dir.display()));
    }
    let rendered: Vec<String> = locks
        .iter()
        .map(|lock| {
            format!(
                "{}: PID {} ({})",
                lock.version,
                lock.pid,
                if lock.is_process_running {
                    "running"
                } else {
                    "stale"
                }
            )
        })
        .collect();
    Some(format!("{} ({})", rendered.join(", "), locks_dir.display()))
}

/// Kept as the entry point `/doctor` uses from the interactive loop
/// (`main.rs:2159`). The slash command's output is the same report the CLI verb
/// prints: legacy registers the same `Doctor` screen behind both surfaces
/// (`src/commands/doctor/doctor.tsx:5-7`).
pub fn doctor_details() -> Result<()> {
    doctor_report()
}

/// The compact lines codeness's `/doctor` pane paints before its "continue"
/// prompt. Headless keeps the exhaustive report above.
pub fn doctor_dialog_lines() -> Vec<String> {
    let paths = crate::config::SettingsPaths::resolve();
    let resolved_paths = paths.as_ref().ok();
    let (rg_working, rg_label) = ripgrep_status();
    let auto_updates = if crate::config::env_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        "disabled (CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC set)".to_owned()
    } else {
        "enabled".to_owned()
    };
    vec![
        "Diagnostics".to_owned(),
        format!(
            "└ Currently running: {} ({})",
            installation_type(),
            crate::bootstrap::legacy_version()
        ),
        format!("└ Path: {}", installation_path()),
        format!(
            "└ Invoked: {}",
            std::env::current_exe()
                .map_or_else(|_| "unknown".to_owned(), |path| path.display().to_string())
        ),
        format!(
            "└ Config install method: {}",
            config_install_method(resolved_paths)
        ),
        format!(
            "└ Search: {} ({})",
            if rg_working { "OK" } else { "Not working" },
            rg_label
        ),
        "Updates".to_owned(),
        format!("└ Auto-updates: {auto_updates}"),
        "└ Auto-update channel: latest".to_owned(),
        "└ Failed to fetch versions".to_owned(),
        "Press Enter to continue…".to_owned(),
    ]
}

// ---------------------------------------------------------------------------
// Sandbox
//
// Port of `src/commands/sandbox-toggle/sandbox-toggle.tsx:10-82` (the command
// body) and `src/components/sandbox/SandboxDoctorSection.tsx:5-39` (the
// `/doctor` section) on top of `rust/sandbox.rs`. Settings writes target the
// local settings source, exactly where the legacy adapter's
// `setSandboxSettings`/`addToExcludedCommands` write
// (`updateSettingsForSource('localSettings', …)`,
// src/utils/sandbox/sandbox-adapter.ts:679-690, 864-871).
//
// Class A for the settings: the mode changes and `exclude` really persist.
// Class C for the interactive menu: legacy renders `<SandboxSettings>` when no
// argument is given; this non-interactive CLI prints the same status line and
// menu option labels, and takes the mode as an argument instead.
// ---------------------------------------------------------------------------

/// Host facts the sandbox surfaces read, mirroring `getPlatform()`
/// (src/utils/platform.ts:11-49), `getWslVersion()` (src/utils/platform.ts:51-79),
/// and `SandboxManager.isSupportedPlatform()` / `checkDependencies()`
/// (@anthropic-ai/sandbox-runtime dist/sandbox/sandbox-manager.js:266-301, read
/// through src/utils/sandbox/sandbox-adapter.ts:451-493).
#[derive(Clone, Debug)]
pub struct SandboxHost {
    /// Legacy `getPlatform()`: `windows` on Windows, `wsl` for Linux under a
    /// Microsoft kernel, else `linux`/`macos`/`unknown`.
    pub platform: crate::sandbox::Platform,
    /// `isSupportedPlatform()`: macOS, plain Linux and WSL2 are supported;
    /// WSL1, Windows and unknown platforms are not.
    pub supported_platform: bool,
    /// `checkDependencies()`: `errors` block sandboxing, `warnings` degrade it.
    pub dependency_check: crate::sandbox::SandboxDependencyCheck,
}

impl SandboxHost {
    /// The real host answer for the machine this binary runs on — never a
    /// guess. On Windows this reports `windows` and unsupported, which is what
    /// legacy `shouldUseSandbox` then resolves to `false`.
    pub fn detect() -> Self {
        let platform = sandbox_host_platform();
        let supported_platform = sandbox_supported_platform(platform);
        Self {
            platform,
            supported_platform,
            dependency_check: sandbox_check_dependencies(platform, supported_platform),
        }
    }

    












     
}

/// Windows-only build: the host is always Windows.
pub fn sandbox_host_platform() -> crate::sandbox::Platform {
    crate::sandbox::Platform::Windows
}

/// `isSupportedPlatform()` on the Windows-only build: Windows native is
/// not a sandboxable platform (legacy's `sandbox_runtime` is mac/linux
/// only), so this is always false.
pub fn sandbox_supported_platform(_platform: crate::sandbox::Platform) -> bool {
    false
}

/// Legacy `/sandbox` `isHidden` on this build
/// (`src/commands/sandbox-toggle/index.ts:39-44`):
/// `!SandboxManager.isSupportedPlatform() || !SandboxManager.isPlatformInEnabledList()`.
///
/// Both inputs are build constants here: [`sandbox_host_platform`] is always
/// `Windows` and [`sandbox_supported_platform`] always `false`, so the first
/// term decides and the answer is constant `true`. That is why the registry may
/// treat this one runtime getter as a fixed display filter (see
/// [`crate::command_registry::is_legacy_hidden`]) without contradicting its rule
/// about per-host/per-session getters.
///
/// `isHidden` filters display only: legacy's dispatcher resolves against the
/// unfiltered command array (`src/commands.ts:696-727`), so `/sandbox` stays
/// registered, callable and on the SDK `slash_commands` wire.
///
/// The `enabledPlatforms` term is unreachable while platform support is a build
/// constant. Whoever adds the first supported backend must add it here (it reads
/// the merged settings, as `isPlatformInEnabledList` does) and revisit this
/// constant in the same change.
pub(crate) fn sandbox_command_hidden() -> bool {
    !sandbox_supported_platform(sandbox_host_platform())
}

/// `checkDependencies()` on the Windows-only build: `supported_platform`
/// is always false on Windows, so this always reports the single
/// `Unsupported platform` error. The rg/bwrap/socat probing for supported
/// hosts was deleted with the macOS/Linux sandbox code it served.
pub fn sandbox_check_dependencies(
    _platform: crate::sandbox::Platform,
    supported_platform: bool,
) -> crate::sandbox::SandboxDependencyCheck {
    let _ = supported_platform;
    crate::sandbox::SandboxDependencyCheck {
        errors: vec!["Unsupported platform".to_owned()],
        warnings: Vec::new(),
    }
}

/// `whichSync` over `PATH` (and `PATHEXT` on Windows).
/// The settings views the sandbox surfaces read: the merged chain
/// (`getSettings_DEPRECATED()`), the local source
/// (`getSettingsForSource('localSettings')`, the write target) and the two
/// lock sources of `areSandboxSettingsLockedByPolicy`
/// (src/utils/sandbox/sandbox-adapter.ts:679-690, 835-837, 519-526).
struct SandboxSettingsViews {
    merged: crate::sandbox::SettingsView,
    local: Option<crate::sandbox::SettingsView>,
    flag: Option<crate::sandbox::SettingsView>,
    policy: Option<crate::sandbox::SettingsView>,
    /// Which settings documents this load REFUSED, carried out of the loader
    /// rather than thrown away with `.settings`. `read` used to end in
    /// `.settings`, which discarded them — the same fail-open shape
    /// r58-secfix closed on the `permissions` path (`config.rs:4236-4283`
    /// carries the reasoning and the legacy lines).
    ///
    /// They are CARRIED HERE and NOT PRINTED, because [`SandboxSettingsViews::read`]
    /// is not one surface but four: `doctor_details`, `sandbox_text_in`
    /// (`/sandbox`), `sandbox_description` (the `/help` and `completion`
    /// descriptions), and — through `command_registry::builtin_description` →
    /// `DiscoveredCommand::builtin` → `main.rs:3599` — the session-start
    /// command catalog. Printing from inside `read` would put a new stderr line
    /// on all of them, including the headless session path that
    /// `tests/api_key_helper_trust_fixture.rs::a_corrupt_arm_is_indistinguishable_from_no_settings_at_all`
    /// pins byte-silent against a no-settings control. So each user-facing
    /// caller that wants the news asks for it; the field exists so it can
    /// without paying for a second settings load.
    errors: Vec<crate::config::ValidationError>,
}

impl SandboxSettingsViews {
    fn read(paths: &crate::config::SettingsPaths) -> Self {
        // Remote/MDM/HKCU policy sources are not loaded on the slash surface;
        // the managed settings file is still read through the policy source.
        let policy_sources = crate::config::PolicySources::default();
        let loaded = crate::config::load_settings_with_errors(
            paths,
            &crate::config::SettingSource::ALL,
            &policy_sources,
            None,
        );
        Self {
            merged: crate::sandbox::SettingsView::new(loaded.settings),
            errors: loaded.errors,
            local: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Local,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
            flag: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Flag,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
            policy: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Policy,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
        }
    }
}

/// Say on stderr which settings documents the sandbox view load refused.
///
/// A deliberate no-op on every surface but `doctor_details`. `report_settings_errors`
/// deduplicates per distinct set of lines (`config.rs:4295-4317`), so when the
/// `permissions` verb has already reported the same refusals in the same process
/// this prints nothing rather than repeating the news; when it has not — which is
/// the case for `codeness doctor --details`, whose own load is the first — it prints
/// `report_settings_errors`' exact bytes, i.e. one line per problem naming the
/// document and the field path, then
/// [`crate::config::SETTINGS_FILE_SKIPPED_NOTICE`].
///
/// That shape — field path + document + the verbatim "skipped entirely" line on
/// stderr — is what r58-secfix shipped at [`effective_policy_settings`]
/// (`commands.rs:3974-3984`), and this mirrors it rather than inventing a second
/// disclosure format for the same loss.
///
/// # Why the doctor path, and why only it
///
/// Legacy's `/doctor` lists these refusals in two independent places:
/// `src/screens/Doctor.tsx:123` collects them (`useSettingsErrors()`), `:134-136`
/// filters them, and `:351` renders an "Invalid Settings" block; and
/// `buildInstallationHealthDiagnostics` pushes
/// `Found invalid settings files: ${fileList}. They will be ignored.`
/// (`src/utils/status.tsx:181-188`, which `useSettingsErrors` is built on). So the
/// command a user runs to ask "what is wrong with my setup" is exactly where legacy
/// DOES say it. Silencing it here would be the anomaly, not surfacing it.
///
/// The other three callers of [`SandboxSettingsViews::read`] are held shut, and the
/// asymmetry is load-bearing rather than timid:
///
///   * `sandbox_text_in` (`/sandbox`) and `sandbox_description` (the `/help` list and
///     `codeness completion`) are status/description surfaces whose bytes existing
///     fixtures compare;
///   * and `sandbox_description` is reached a fourth way that settles it —
///     `command_registry::builtin_description` runs for every builtin while building
///     the `system/init` catalog at `main.rs:3599`, i.e. inside an ordinary `-p`
///     session start. `tests/api_key_helper_trust_fixture.rs::
///     a_corrupt_arm_is_indistinguishable_from_no_settings_at_all` (`:1037-1086`,
///     stream comparison at `:1077-1083`) requires a run with schema-invalid settings
///     to say NOTHING more than a run with no settings at all. Surfacing from inside
///     `read` would have broken that pin through a path its author was checking —
///     §1 and §4 of `.loop/r58-lanes/SECFIX-NEXT-SITE.md` treat them as separate
///     collisions, and on this host they are the same one.
fn report_sandbox_settings_refusals(views: &SandboxSettingsViews) {
    if views.errors.is_empty() {
        return;
    }
    crate::config::report_settings_errors(&crate::config::SettingsWithErrors {
        // The document is already in `views.merged`; only the refusals are news,
        // and `report_settings_errors` reads `.errors` alone.
        settings: serde_json::Value::Null,
        errors: views.errors.clone(),
    });
}

/// All-default views, used when the settings chain cannot even be located.
fn sandbox_default_views() -> SandboxSettingsViews {
    SandboxSettingsViews {
        merged: crate::sandbox::SettingsView::new(serde_json::json!({})),
        local: None,
        flag: None,
        policy: None,
        errors: Vec::new(),
    }
}

/// `figures` glyphs, the values of the `tick`, `warning` and `circle` entries
/// the legacy description getter uses.
const SANDBOX_ICON_TICK: &str = "\u{2714}";
const SANDBOX_ICON_WARNING: &str = "\u{26A0}";
const SANDBOX_ICON_CIRCLE: &str = "\u{25EF}";

/// `SandboxManager.isSandboxingEnabled()` as a boolean, with the real
/// `supported_platform` and dependency results fed into the `rust/sandbox.rs`
/// port.
///
/// THIS IS NOT THE ANSWER THE EXECUTOR GIVES. The predicate it ports reads
/// platform support, the dependency check, `enabledPlatforms` and the
/// `sandbox.enabled` setting — and nothing else (`rust/sandbox.rs:1216-1233`).
/// It cannot see whether this build has a sandbox runtime, because legacy has
/// no such gap: its `SandboxManager.initialize()` always produces a
/// `wrapWithSandbox` before `shouldUseSandbox()` can answer `true`
/// (`sandbox-adapter.ts:711-717` *throws* when initialization did not
/// complete). The Rust port has no `initialize()` yet, so
/// `install_sandbox_session` is called with `runtime: None` (`rust/main.rs:300-308`)
/// and the per-command gate answers `false` for every command even while this
/// function returns `true`. Pair every use of it with
/// [`sandbox_session_wraps`] before anything is claimed to the user.
fn sandbox_is_effectively_enabled(views: &SandboxSettingsViews, host: &SandboxHost) -> bool {
    crate::sandbox::js_truthy(&crate::sandbox::is_sandboxing_enabled(
        &views.merged,
        host.supported_platform,
        &host.dependency_check,
        Some(&views.merged),
        host.platform,
    ))
}

/// Whether this process's installed sandbox gate will actually wrap a command.
///
/// This is the effective per-command decision, read back from the same seam the
/// executor consults (`rust/tools/shell_tools.rs`: `SANDBOX_GATE.settings`), so
/// it already folds in the `runtime: Option<SandboxRuntime>` input that
/// [`sandbox_is_effectively_enabled`] structurally cannot see. `plan_sandbox_session`
/// installs it from `SandboxSessionKind::gate_enabled()`, which is true only for
/// `Wrapping` (`rust/tools/shell_tools.rs:636-638, 705-709`), and
/// `confirm_install` rewrites it to `false` if the install did not land
/// (`rust/tools/shell_tools.rs:723-741`). A detached gate (`None`) is `false`:
/// with no settings installed, `evaluate` runs every command bare
/// (`rust/tools/shell_tools.rs:514-519`).
///
/// Reading it is the whole fix for the label: the status line must not claim a
/// sandbox that the gate will not apply, and this is the only input that
/// distinguishes "the user asked for one" from "one is running".
fn sandbox_session_wraps() -> bool {
    crate::tools::shell_tools::sandbox_gate_settings()
        .is_some_and(|settings| settings.sandboxing_enabled)
}

/// `SandboxManager.isAutoAllowBashIfSandboxedEnabled()`.
fn sandbox_auto_allow_enabled(views: &SandboxSettingsViews) -> bool {
    crate::sandbox::js_truthy(&crate::sandbox::is_auto_allow_bash_if_sandboxed_enabled(
        &views.merged,
    ))
}

/// The legacy `/sandbox` description getter
/// (src/commands/sandbox-toggle/index.ts:7-37), verbatim *when the session's
/// sandbox is actually being applied*.
///
/// The one place the port cannot stay byte-identical to legacy is the
/// configured-but-unenforced state, and it exists only because this build is
/// not legacy: see [`sandbox_is_effectively_enabled`] and
/// [`sandbox_session_wraps`]. Legacy's `isSandboxingEnabled()` *is* the
/// effective state there (no runtime, no `true` — `sandbox-adapter.ts:711-717`
/// throws), so the extra clause it needs cannot be ported as text. It has to be
/// added where the two answers diverge.
fn sandbox_status_line(views: &SandboxSettingsViews, host: &SandboxHost) -> String {
    sandbox_status_line_enforced(views, host, sandbox_session_wraps())
}

/// The status line with the enforcement answer supplied rather than read from
/// the process-global gate, so both states are assertable without installing a
/// `true` gate that a concurrently running `execute` test could see
/// (`rust/tools/shell_tools.rs:1575-1582` records exactly that hazard).
fn sandbox_status_line_enforced(
    views: &SandboxSettingsViews,
    host: &SandboxHost,
    enforced: bool,
) -> String {
    let configured = sandbox_is_effectively_enabled(views, host);
    let auto_allow = sandbox_auto_allow_enabled(views);
    let allow_unsandboxed = crate::sandbox::js_truthy(
        &crate::sandbox::are_unsandboxed_commands_allowed(&views.merged),
    );
    let locked = crate::sandbox::are_sandbox_settings_locked_by_policy(
        views.flag.as_ref(),
        views.policy.as_ref(),
    );
    // `configured && !enforced` is a security claim, so it does not get the
    // tick: the same ⚠ [`crate::sandbox::startup_decision`] prints for
    // "Commands will run WITHOUT sandboxing" is the honest glyph here.
    //
    // NOT wired to `crate::sandbox::sandbox_status`, and never will be as a
    // *description*: its `PlatformUnsupported` arm is the invocation error
    // (`sandbox-toggle.tsx:14-20`), not the `description` getter
    // (`index.ts:7-37`), and mounting it here would put an "Error:" string on
    // the SDK `slash_commands` wire and the hidden exact-name typeahead. The
    // visibility decision that this comment used to gate is recorded in
    // `.loop/24h-100/decisions/W2-D-sandbox.md`: `/sandbox` is hidden from
    // human-facing advertisers where legacy hides it
    // (`index.ts:39-44`, constant true on this Windows-only build), while this
    // text stays the one legacy's getter would render on this host.
    let icon = if !host.dependency_check.errors.is_empty() || (configured && !enforced) {
        SANDBOX_ICON_WARNING
    } else if configured {
        SANDBOX_ICON_TICK
    } else {
        SANDBOX_ICON_CIRCLE
    };
    let mut status = "sandbox disabled".to_owned();
    if configured {
        status = if auto_allow {
            "sandbox enabled (auto-allow)".to_owned()
        } else {
            "sandbox enabled".to_owned()
        };
        if allow_unsandboxed {
            status.push_str(", fallback allowed");
        }
        if !enforced {
            // The clause a reader must not be able to skim past: the settings
            // ask for a sandbox, this session is not running one, so neither
            // the network nor the filesystem restrictions apply.
            status.push_str(", NOT ENFORCED (no sandbox runtime \u{2014} commands run direct)");
        }
    }
    if locked {
        status.push_str(" (managed)");
    }
    format!("{icon} {status} (\u{23CE} to configure)")
}

/// The `(mode, label)` pairs of the legacy mode menu
/// (src/components/sandbox/SandboxSettings.tsx:61-96), verbatim.
fn sandbox_mode_labels() -> [(&'static str, &'static str); 3] {
    [
        ("auto-allow", "Sandbox BashTool, with auto-allow"),
        ("regular", "Sandbox BashTool, with regular permissions"),
        ("disabled", "No Sandbox"),
    ]
}

/// The non-interactive form of the legacy `<SandboxSettings>` menu: the status
/// line plus the same option labels, with the current mode marked.
///
/// The mode marker is deliberately a *settings* answer (`which mode did the user
/// pick`), while the status line above it is the *effective* answer (`is this
/// session wrapping anything`). Collapsing the two is exactly how a configured
/// sandbox came to be reported as an enforced one.
fn sandbox_menu_text(views: &SandboxSettingsViews, host: &SandboxHost) -> String {
    sandbox_menu_text_enforced(views, host, sandbox_session_wraps())
}

fn sandbox_menu_text_enforced(
    views: &SandboxSettingsViews,
    host: &SandboxHost,
    enforced: bool,
) -> String {
    let enabled = sandbox_is_effectively_enabled(views, host);
    let current = if !enabled {
        "disabled"
    } else if sandbox_auto_allow_enabled(views) {
        "auto-allow"
    } else {
        "regular"
    };
    let mut lines = vec![
        sandbox_status_line_enforced(views, host, enforced),
        "Available modes:".to_owned(),
    ];
    for (mode, label) in sandbox_mode_labels() {
        lines.push(format!(
            "  {mode} — {label}{}",
            if mode == current { " (current)" } else { "" }
        ));
    }
    lines.push(
        "Use `/sandbox auto-allow|regular|disabled` to change the mode, or `/sandbox exclude \
         \"command pattern\"` to exclude a command."
            .to_owned(),
    );
    lines.join("\n")
}

/// `SandboxManager.setSandboxSettings` (sandbox-adapter.ts:669-691) plus the
/// menu confirmation texts (SandboxSettings.tsx:119-137), verbatim.
fn sandbox_apply_mode(
    paths: &crate::config::SettingsPaths,
    views: &SandboxSettingsViews,
    mode: &str,
) -> Result<String> {
    let (enabled, auto_allow, confirmation) = match mode {
        "auto-allow" => (
            true,
            true,
            "\u{2713} Sandbox enabled with auto-allow for bash commands",
        ),
        "regular" => (
            true,
            false,
            "\u{2713} Sandbox enabled with regular bash permissions",
        ),
        "disabled" => (false, false, "\u{25CB} Sandbox disabled"),
        other => bail!("unknown sandbox mode {other}"),
    };
    let existing_sandbox = views
        .local
        .as_ref()
        .and_then(|settings| settings.get(&["sandbox"]));
    let merged = crate::sandbox::merge_sandbox_settings(
        existing_sandbox,
        &crate::sandbox::SandboxSettingsOptions {
            enabled: Some(enabled),
            auto_allow_bash_if_sandboxed: Some(auto_allow),
            allow_unsandboxed_commands: None,
        },
    );
    crate::config::update_settings_for_source(
        paths,
        crate::config::SettingSource::Local,
        &serde_json::json!({ "sandbox": merged }),
    )?;
    Ok(confirmation.to_owned())
}

/// `commandPattern.replace(/^["']|["']$/g, '')`: one leading and one trailing
/// quote come off (sandbox-toggle.tsx:61).
fn sandbox_strip_quotes(value: &str) -> String {
    let mut text = value;
    if let Some(rest) = text.strip_prefix(['"', '\'']) {
        text = rest;
    }
    if let Some(rest) = text.strip_suffix(['"', '\'']) {
        text = rest;
    }
    text.to_owned()
}

/// The local settings path made relative to the working directory, with the
/// host separator (Node `relative(cwd, …)`); the `.codeness` literal is the
/// fallback for a missing path (sandbox-toggle.tsx:67-68).
fn sandbox_local_settings_relative(paths: &crate::config::SettingsPaths) -> String {
    let relative = paths
        .project_settings_file(crate::config::SettingSource::Local)
        .and_then(|file| {
            file.strip_prefix(&paths.cwd)
                .ok()
                .map(|relative| relative.to_string_lossy().into_owned())
        });
    match relative {
        Some(relative) if !relative.is_empty() => relative,
        _ => ".codeness/settings.local.json".replace('/', std::path::MAIN_SEPARATOR_STR),
    }
}

/// `addToExcludedCommands` (sandbox-adapter.ts:828-874) through the rust port,
/// then the legacy confirmation with the settings path made relative
/// (sandbox-toggle.tsx:51-70).
fn sandbox_exclude_command(
    paths: &crate::config::SettingsPaths,
    views: &SandboxSettingsViews,
    command_pattern: &str,
) -> Result<String> {
    let clean_pattern = sandbox_strip_quotes(command_pattern);
    let existing = views
        .local
        .as_ref()
        .map(crate::sandbox::SettingsView::as_value);
    let result = crate::sandbox::add_to_excluded_commands(&clean_pattern, None, existing);
    if let Some(updated_sandbox) = result.updated_sandbox_settings {
        crate::config::update_settings_for_source(
            paths,
            crate::config::SettingSource::Local,
            &serde_json::json!({ "sandbox": updated_sandbox }),
        )?;
    }
    Ok(format!(
        "Added \"{clean_pattern}\" to excluded commands in {}",
        sandbox_local_settings_relative(paths)
    ))
}

/// Windows-only build: sandboxing is unsupported on Windows, so this is
/// the only message.
fn sandbox_unsupported_platform_message(_platform: crate::sandbox::Platform) -> String {
    "Error: Sandboxing is currently only supported on macOS, Linux, and WSL2.".to_owned()
}

/// `/sandbox [auto-allow|regular|disabled|exclude "command pattern"]` — port
/// of `src/commands/sandbox-toggle/sandbox-toggle.tsx:10-82`.
pub fn sandbox_text(state: &SlashState, args: &str) -> Result<String> {
    sandbox_text_with_host(state, &SandboxHost::detect(), args)
}

/// Same, with the host facts supplied (tests, callers that already probed).
pub fn sandbox_text_with_host(
    state: &SlashState,
    host: &SandboxHost,
    args: &str,
) -> Result<String> {
    sandbox_text_in(&state.settings(), host, args)
}

/// Same, with the settings paths supplied.
pub fn sandbox_text_in(
    paths: &crate::config::SettingsPaths,
    host: &SandboxHost,
    args: &str,
) -> Result<String> {
    // sandbox-toggle.tsx:14-20. Checked before the settings chain is read; the
    // legacy command returns the same message before touching anything.
    if !host.supported_platform {
        return Ok(sandbox_unsupported_platform_message(host.platform));
    }
    let views = SandboxSettingsViews::read(paths);
    // sandbox-toggle.tsx:26-30 (undocumented `sandbox.enabledPlatforms`).
    if !crate::sandbox::is_platform_in_enabled_list(Some(&views.merged), host.platform) {
        return Ok(format!(
            "Error: Sandboxing is disabled for this platform ({}) via the enabledPlatforms setting.",
            host.platform.as_str()
        ));
    }
    // sandbox-toggle.tsx:33-37.
    if crate::sandbox::are_sandbox_settings_locked_by_policy(
        views.flag.as_ref(),
        views.policy.as_ref(),
    ) {
        return Ok(
            "Error: Sandbox settings are overridden by a higher-priority configuration and \
             cannot be changed locally."
                .to_owned(),
        );
    }
    let trimmed = crate::sandbox::js_trim(args);
    if trimmed.is_empty() {
        // Legacy shows `<SandboxSettings …/>` here; this CLI prints the same
        // status line and mode labels instead.
        return Ok(sandbox_menu_text(&views, host));
    }
    let subcommand = trimmed.split(' ').next().unwrap_or_default();
    match subcommand {
        "exclude" => {
            let rest: String = trimmed.chars().skip("exclude ".chars().count()).collect();
            let command_pattern = crate::sandbox::js_trim(&rest);
            if command_pattern.is_empty() {
                return Ok(
                    "Error: Please provide a command pattern to exclude (e.g., /sandbox exclude \
                     \"npm run test:*\")"
                        .to_owned(),
                );
            }
            sandbox_exclude_command(paths, &views, command_pattern)
        }
        "auto-allow" | "regular" | "disabled" => sandbox_apply_mode(paths, &views, subcommand),
        // The legacy list is `Available subcommand: exclude`; the Rust CLI also
        // takes the three menu modes, so the list names them.
        other => Ok(format!(
            "Error: Unknown subcommand \"{other}\". Available subcommands: auto-allow, regular, \
             disabled, exclude"
        )),
    }
}

/// The `/sandbox` entry shown by `/help` and the suggestion list: the legacy
/// dynamic description getter evaluated against the real host and settings.
pub fn sandbox_description() -> String {
    let host = SandboxHost::detect();
    let views = crate::config::SettingsPaths::resolve()
        .map(|paths| SandboxSettingsViews::read(&paths))
        .unwrap_or_else(|_| sandbox_default_views());
    sandbox_status_line(&views, &host)
}

/// `SandboxDoctorSection` (src/components/sandbox/SandboxDoctorSection.tsx:5-39)
/// as the plain-text block `/doctor` prints. `None` when the section is empty:
/// unsupported platform, sandbox not enabled in settings, or a clean
/// dependency check with no warnings.
pub fn sandbox_doctor_section(
    supported_platform: bool,
    sandbox_enabled_in_settings: bool,
    dependency_check: &crate::sandbox::SandboxDependencyCheck,
) -> Option<String> {
    if !supported_platform || !sandbox_enabled_in_settings {
        return None;
    }
    let has_errors = !dependency_check.errors.is_empty();
    let has_warnings = !dependency_check.warnings.is_empty();
    if !has_errors && !has_warnings {
        return None;
    }
    let status = if has_errors {
        "Missing dependencies"
    } else {
        "Available (with warnings)"
    };
    let mut lines = vec!["Sandbox".to_owned(), format!("└ Status: {status}")];
    lines.extend(
        dependency_check
            .errors
            .iter()
            .map(|error| format!("└ {error}")),
    );
    lines.extend(
        dependency_check
            .warnings
            .iter()
            .map(|warning| format!("└ {warning}")),
    );
    if has_errors {
        lines.push("└ Run /sandbox for install instructions".to_owned());
    }
    Some(format!("{}\n", lines.join("\n")))
}

// ---------------------------------------------------------------------------
// Interactive slash-command surface.
//
// Every handler below performs its own real side effect (reading credentials,
// writing configuration, scanning the filesystem, running git or gh) and
// returns the exact text the interactive loop prints. Nothing here reports
// success for work it did not do.
// ---------------------------------------------------------------------------

/// Resolve the Rust configuration home (`CODENESS_CONFIG_DIR` or `~/.codeness`).
pub fn config_home_dir() -> Result<std::path::PathBuf> {
    if let Some(value) = std::env::var_os("CODENESS_CONFIG_DIR") {
        if !value.is_empty() {
            return Ok(std::path::PathBuf::from(value));
        }
    }
    Ok(crate::config::home_dir()
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?
        .join(".codeness"))
}

/// Presence rule: set to anything except an explicit negative. This is the
/// right helper for **terminal / IDE detection**, where the variable's value is
/// an opaque token (`CURSOR_TRACE_ID` is a GUID, `ConEmuPID` a number) and only
/// its existence matters. Legacy probes those with a bare `process.env.X`
/// (src/utils/env.ts:144, 166, 213-215) — that is *mere* presence, which is even
/// looser than this helper (JS treats the string `"0"` as truthy, so
/// `CURSOR_TRACE_ID=0` still detects Cursor there and not here). The point is it
/// is NOT the `{1,true,yes,on}` allowlist, so a GUID must count.
///
/// It is also the right helper for the `CODENESS_*` local stand-ins below, which
/// have **no legacy counterpart at all** (`grep -r CODENESS_ src/` is empty): with
/// no legacy rule to diverge from, there is no parity claim to break.
///
/// Do NOT reach for it when porting a legacy `isEnvTruthy(...)` call — that
/// helper accepts only `1|true|yes|on`, so `SOME_FLAG=2` is truthy here and falsy
/// there. Use [`crate::config::env_truthy`] instead. Six call sites got this wrong
/// until 2026-10-12: three in `SlashGates::from_env` (fixed at 8b5f72f) plus
/// `DISABLE_EXTRA_USAGE_COMMAND`, `CLAUDE_CODE_DISABLE_FAST_MODE` and
/// `DISABLE_UPGRADE_COMMAND`; see
/// `docs/rust-rewrite/DEFECT-env-flag-vs-isEnvTruthy.md`. The old name was
/// `env_flag`, which made an allowlist call site look interchangeable with this
/// one; the explicit name is the guard against repeating that port.
pub fn env_present_and_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| env_present_and_on_value(&value))
}

/// The value-level half of [`env_present_and_on`], shared with
/// `SlashGates::resolve` so the presence rule has exactly one definition.
fn env_present_and_on_value(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
}

fn config_string(key: &str) -> Option<String> {
    let path = rust_config_file_path().ok()?;
    let config = read_json_object_or_default(&path).ok()?;
    config
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn config_bool(key: &str) -> Option<bool> {
    let path = rust_config_file_path().ok()?;
    let config = read_json_object_or_default(&path).ok()?;
    config.get(key).and_then(serde_json::Value::as_bool)
}

/// Read one persisted native-config value for the interactive `/config`
/// editor. This is the read half of [`set_config_editor_value`]'s fallback.
pub fn config_value(key: &str) -> Option<serde_json::Value> {
    let path = rust_config_file_path().ok()?;
    let config = read_json_object_or_default(&path).ok()?;
    let effective_settings = || {
        let paths = crate::config::SettingsPaths::resolve_with_settings(
            settings_override_argument().as_deref(),
        )
        .ok()?;
        let enabled = crate::config::enabled_setting_sources();
        let policy = crate::config::local_policy_sources(&paths);
        Some(crate::config::load_settings_with_errors(&paths, &enabled, &policy, None).settings)
    };
    // The runtime resolves the settings chain above the native config.json
    // shim. Showing the config.json copy here made `/config` disagree with
    // the value the session was actually using.
    match key {
        "outputStyle"
        | "language"
        | "spinnerTipsEnabled"
        | "prefersReducedMotion"
        | "fastMode"
        | "autoUpdatesChannel" => {
            if let Some(value) =
                effective_settings().and_then(|settings| settings.get(key).cloned())
            {
                return Some(value);
            }
        }
        "defaultPermissionMode" => {
            if let Some(value) = effective_settings()
                .and_then(|settings| settings.get("permissions").cloned())
                .and_then(|permissions| permissions.get("defaultMode").cloned())
            {
                return Some(value);
            }
        }
        "showPrStatusFooter" => {
            if let Some(value) = effective_settings()
                .and_then(|settings| settings.get("prStatusFooterEnabled").cloned())
            {
                return Some(value);
            }
        }
        _ => {}
    }
    match key {
        "alwaysThinkingEnabled" => effective_settings()
            .and_then(|settings| settings.get("alwaysThinkingEnabled").cloned())
            .or_else(|| config.get("alwaysThinkingEnabled").cloned()),
        "defaultPermissionMode" => config
            .get("permissions")
            .and_then(|value| value.get("defaultMode"))
            .cloned(),
        "showPrStatusFooter" => config.get("prStatusFooterEnabled").cloned(),
        "notifChannel" => config.get("preferredNotifChannel").cloned(),
        _ => config.get(key).cloned(),
    }
}

fn set_config_value(key: &str, value: serde_json::Value) -> Result<()> {
    let path = rust_config_file_path()?;
    let mut config = read_json_object_or_default(&path)?;
    config.insert(key.to_owned(), value);
    write_json_object(&path, &config)
}

/// The value of the `--settings` flag as the process was started, or `None`.
///
/// The interactive TUI is built without `Options`, so the settings override is
/// recovered from argv here instead of threading a second copy through
/// `run_with_plugins_and_models`. Both spellings clap accepts are recognized.
pub fn settings_override_argument() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        if let Some(value) = argument.strip_prefix("--settings=") {
            return Some(value.to_owned());
        }
        if argument == "--settings" {
            return args.next();
        }
    }
    None
}

/// One editable row of the `/config` dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigEditorEntry {
    pub key: &'static str,
    pub label: &'static str,
    pub value: String,
    pub options: Vec<&'static str>,
}

fn config_editor_options(key: &str) -> Vec<&'static str> {
    match key {
        "theme" => THEME_OPTIONS.iter().map(|(name, _)| *name).collect(),
        "editorMode" => vec!["normal", "vim"],
        _ => Vec::new(),
    }
}

fn config_editor_current(key: &str) -> String {
    match key {
        "theme" => config_string("theme").unwrap_or_else(|| "dark".into()),
        "editorMode" => normalize_editor_mode(&config_string("editorMode").unwrap_or_default())
            .unwrap_or_else(|_| "normal".into()),
        _ => String::new(),
    }
}

/// The rows the interactive `/config` dialog edits.
pub fn config_editor_entries() -> Vec<ConfigEditorEntry> {
    [("theme", "Theme"), ("editorMode", "Editor mode")]
        .into_iter()
        .map(|(key, label)| ConfigEditorEntry {
            key,
            label,
            value: config_editor_current(key),
            options: config_editor_options(key),
        })
        .collect()
}

/// Persist one edited value, validating it through the same normalizer the
/// text commands use.
pub fn set_config_editor_value(key: &str, value: &str) -> Result<String> {
    let normalized = match key {
        "theme" => normalize_theme(value)?,
        "editorMode" => normalize_editor_mode(value)?,
        _ => value.to_owned(),
    };
    let persisted = match normalized.as_str() {
        "true" => serde_json::Value::Bool(true),
        "false" => serde_json::Value::Bool(false),
        other => serde_json::from_str::<serde_json::Value>(other)
            .ok()
            .filter(|value| !value.is_string())
            .unwrap_or_else(|| serde_json::Value::String(normalized.clone())),
    };
    if key == "customApiProvider" {
        let id = config_string("current_provider_id").context("no current provider to edit")?;
        provider_set_command(&[id, "--format".to_owned(), normalized.clone()])?;
        return Ok(normalized);
    }
    if key == "model" && normalized == "default" {
        // The picker's Default row is `mainLoopModel: null` in legacy
        // (`Config.tsx:209-235`), i.e. "no override", not a model named
        // `default`. Remove the stored key instead of persisting it.
        let path = rust_config_file_path()?;
        let mut config = read_json_object_or_default(&path)?;
        config.remove("model");
        write_json_object(&path, &config)?;
        return Ok(normalized);
    }
    let settings_source = match key {
        "spinnerTipsEnabled" | "prefersReducedMotion" | "outputStyle" => {
            Some(crate::config::SettingSource::Local)
        }
        "language" | "fastMode" | "autoUpdatesChannel" => Some(crate::config::SettingSource::User),
        _ => None,
    };
    if let Some(source) = settings_source {
        let paths = crate::config::SettingsPaths::resolve_with_settings(
            settings_override_argument().as_deref(),
        )?;
        // `LanguagePicker` writes `language` straight from its text field;
        // leaving it empty clears the user setting (`language: undefined` in
        // `Config.tsx:1693`) rather than persisting an empty string, which would
        // otherwise win the settings chain and display as a blank language.
        let update = if key == "language" && normalized.is_empty() {
            serde_json::json!({ key: serde_json::Value::Null })
        } else {
            serde_json::json!({ key: persisted })
        };
        crate::config::update_settings_for_source(&paths, source, &update)?;
    } else if key == "alwaysThinkingEnabled" {
        // `Config.tsx:470-474`: the user settings source carries
        // `alwaysThinkingEnabled`, and enabling removes the key while
        // disabling stores `false`. The runtime reads that same chain
        // (`main.rs:13706`), not the top-level config.json slot.
        let paths = crate::config::SettingsPaths::resolve_with_settings(
            settings_override_argument().as_deref(),
        )?;
        let update = if normalized == "false" {
            serde_json::json!({ "alwaysThinkingEnabled": false })
        } else {
            serde_json::json!({ "alwaysThinkingEnabled": null })
        };
        crate::config::update_settings_for_source(
            &paths,
            crate::config::SettingSource::User,
            &update,
        )?;
    } else if key == "defaultPermissionMode" {
        let paths = crate::config::SettingsPaths::resolve_with_settings(
            settings_override_argument().as_deref(),
        )?;
        crate::config::update_settings_for_source(
            &paths,
            crate::config::SettingSource::User,
            &serde_json::json!({
                "permissions": {
                    "defaultMode": persisted
                }
            }),
        )?;
    } else {
        let key = match key {
            "showPrStatusFooter" => "prStatusFooterEnabled",
            "notifChannel" => "preferredNotifChannel",
            other => other,
        };
        set_config_value(key, persisted)?;
    }
    Ok(normalized)
}

/// One row of the `/hooks` menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookMenuEntry {
    pub event: String,
    pub command: String,
    pub args: usize,
    pub matcher: Option<String>,
    pub path: std::path::PathBuf,
}

/// Where a configured hook was loaded from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum HookMenuSource {
    UserSettings,
    ProjectSettings,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    LocalSettings,
    PluginHook,
    SessionHook,
    BuiltinHook,
    Custom,
}

impl HookMenuSource {
    /// codeness's `hookSourceDescriptionDisplayString`.
    pub fn description(self) -> &'static str {
        match self {
            Self::UserSettings => "User settings (~/.codeness/settings.json)",
            Self::ProjectSettings => "Project settings (.codeness/settings.json)",
            Self::LocalSettings => "Local settings (.codeness/settings.local.json)",
            Self::PluginHook => "Plugin hooks (~/.codeness/plugins/*/hooks/hooks.json)",
            Self::SessionHook => "Session hooks (in-memory, temporary)",
            Self::BuiltinHook => "Built-in hooks (registered internally by Claude Code)",
            Self::Custom => "Custom hook config",
        }
    }

    /// codeness's `hookSourceHeaderDisplayString`.
    pub fn header(self) -> &'static str {
        match self {
            Self::UserSettings => "User Settings",
            Self::ProjectSettings => "Project Settings",
            Self::LocalSettings => "Local Settings",
            Self::PluginHook => "Plugin Hooks",
            Self::SessionHook => "Session Hooks",
            Self::BuiltinHook => "Built-in Hooks",
            Self::Custom => "Custom Hooks",
        }
    }
}

/// Detailed read-only projection used by `/hooks`' list and detail screens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookMenuDetail {
    pub event: String,
    pub hook_type: String,
    pub content: String,
    pub args: usize,
    pub matcher: Option<String>,
    pub source: HookMenuSource,
    pub plugin_name: Option<String>,
    pub status_message: Option<String>,
    pub path: std::path::PathBuf,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HookMenuDetail {
    /// The label codeness's `getContentFieldLabel` assigns to this hook type.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn content_label(&self) -> &'static str {
        match self.hook_type.as_str() {
            "prompt" | "agent" => "Prompt",
            "http" => "URL",
            "command" => "Command",
            _ => "Content",
        }
    }

    /// codeness's `getHookDisplayText`: the status message overrides the content.
    pub fn display_text(&self) -> &str {
        self.status_message
            .as_deref()
            .filter(|message| !message.is_empty())
            .unwrap_or(&self.content)
    }

    pub fn source_description(&self) -> String {
        if self.source == HookMenuSource::Custom {
            format!("Custom hook config ({})", self.path.display())
        } else {
            self.source.description().to_owned()
        }
    }

    pub fn source_header(&self) -> String {
        match (self.source, self.plugin_name.as_deref()) {
            (HookMenuSource::PluginHook, Some(plugin)) => {
                format!("{} ({plugin})", self.source.header())
            }
            _ => self.source.header().to_owned(),
        }
    }
}

/// Read hook configuration as menu rows. The file precedence is the same one
/// [`hooks_text`] documents.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_menu_entries(project: &std::path::Path) -> Result<Vec<HookMenuEntry>> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CODENESS_HOOKS_CONFIG") {
        candidates.push(std::path::PathBuf::from(path));
    }
    candidates.push(project.join(".codeness/hooks.json"));
    candidates.push(project.join(".claude/hooks.json"));
    if let Some(config_dir) = std::env::var_os("CODENESS_CONFIG_DIR") {
        candidates.push(std::path::PathBuf::from(config_dir).join("hooks.json"));
    }
    for path in candidates {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            continue;
        }
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("invalid hook config {}", path.display()))?;
        let Some(entries) = value.as_object() else {
            bail!("hook config {} must be a JSON object", path.display());
        };
        return Ok(entries
            .iter()
            .map(|(event, entry)| HookMenuEntry {
                event: event.clone(),
                command: entry
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unsupported>")
                    .to_owned(),
                args: entry
                    .get("args")
                    .and_then(serde_json::Value::as_array)
                    .map_or(0, Vec::len),
                matcher: entry
                    .get("matcher")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
                path: path.clone(),
            })
            .collect());
    }
    Ok(Vec::new())
}

/// Read hook configuration with the fields codeness's `/hooks` detail view shows.
///
/// Both this port's compact event map and codeness's settings shape are accepted:
///
/// ```json
/// {"PreToolUse": {"command": "lint.sh", "matcher": "Bash"}}
/// {"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [
///   {"type": "command", "command": "lint.sh", "statusMessage": "Linting"}]}]}}
/// ```
pub fn hook_menu_details(project: &std::path::Path) -> Result<Vec<HookMenuDetail>> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CODENESS_HOOKS_CONFIG") {
        candidates.push((std::path::PathBuf::from(path), HookMenuSource::Custom));
    }
    candidates.push((
        project.join(".codeness/hooks.json"),
        HookMenuSource::ProjectSettings,
    ));
    candidates.push((
        project.join(".claude/hooks.json"),
        HookMenuSource::ProjectSettings,
    ));
    if let Some(config_dir) = std::env::var_os("CODENESS_CONFIG_DIR") {
        candidates.push((
            std::path::PathBuf::from(config_dir).join("hooks.json"),
            HookMenuSource::UserSettings,
        ));
    }

    for (path, source) in candidates {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            continue;
        }
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)
            .with_context(|| format!("invalid hook config {}", path.display()))?;
        let spec = value.get("hooks").unwrap_or(&value);
        let Some(events) = spec.as_object() else {
            bail!("hook config {} must be a JSON object", path.display());
        };
        let mut details = Vec::new();
        for (event, entries) in events {
            collect_hook_menu_details(event, entries, source, &path, &mut details)?;
        }
        return Ok(details);
    }
    Ok(Vec::new())
}

fn collect_hook_menu_details(
    event: &str,
    value: &serde_json::Value,
    source: HookMenuSource,
    path: &std::path::Path,
    out: &mut Vec<HookMenuDetail>,
) -> Result<()> {
    match value {
        serde_json::Value::Array(entries) => {
            for entry in entries {
                let Some(object) = entry.as_object() else {
                    out.push(unsupported_hook_detail(event, entry, None, source, path));
                    continue;
                };
                if let Some(hooks) = object.get("hooks") {
                    let hooks = hooks.as_array().with_context(|| {
                        format!("hook matcher for {event} must contain a hooks array")
                    })?;
                    let matcher = object
                        .get("matcher")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    for hook in hooks {
                        out.push(hook_detail_from_value(
                            event,
                            hook,
                            matcher.clone(),
                            source,
                            path,
                        ));
                    }
                } else {
                    let matcher = object
                        .get("matcher")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    out.push(hook_detail_from_value(event, entry, matcher, source, path));
                }
            }
        }
        serde_json::Value::Object(object) => {
            if let Some(hooks) = object.get("hooks") {
                let hooks = hooks.as_array().with_context(|| {
                    format!("hook matcher for {event} must contain a hooks array")
                })?;
                let matcher = object
                    .get("matcher")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                for hook in hooks {
                    out.push(hook_detail_from_value(
                        event,
                        hook,
                        matcher.clone(),
                        source,
                        path,
                    ));
                }
            } else {
                let matcher = object
                    .get("matcher")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                out.push(hook_detail_from_value(event, value, matcher, source, path));
            }
        }
        _ => out.push(unsupported_hook_detail(event, value, None, source, path)),
    }
    Ok(())
}

fn hook_detail_from_value(
    event: &str,
    value: &serde_json::Value,
    matcher: Option<String>,
    source: HookMenuSource,
    path: &std::path::Path,
) -> HookMenuDetail {
    let Some(object) = value.as_object() else {
        return unsupported_hook_detail(event, value, matcher, source, path);
    };
    let hook_type = object
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("command")
        .to_owned();
    let content = match hook_type.as_str() {
        "prompt" | "agent" => object.get("prompt"),
        "http" => object.get("url"),
        _ => object.get("command"),
    }
    .and_then(serde_json::Value::as_str)
    .unwrap_or("<unsupported>")
    .to_owned();
    let plugin_name = object
        .get("pluginName")
        .or_else(|| object.get("plugin"))
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let source = if plugin_name.is_some() {
        HookMenuSource::PluginHook
    } else {
        source
    };
    HookMenuDetail {
        event: event.to_owned(),
        hook_type,
        content,
        args: object
            .get("args")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len),
        matcher,
        source,
        plugin_name,
        status_message: object
            .get("statusMessage")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        path: path.to_path_buf(),
    }
}

fn unsupported_hook_detail(
    event: &str,
    value: &serde_json::Value,
    matcher: Option<String>,
    source: HookMenuSource,
    path: &std::path::Path,
) -> HookMenuDetail {
    HookMenuDetail {
        event: event.to_owned(),
        hook_type: "command".to_owned(),
        content: value.as_str().unwrap_or("<unsupported>").to_owned(),
        args: 0,
        matcher,
        source,
        plugin_name: None,
        status_message: None,
        path: path.to_path_buf(),
    }
}

/// One permission rule the interactive `/permissions` dialog lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionEditorRule {
    pub source: crate::permissions::PermissionRuleSource,
    pub behavior: crate::permissions::PermissionRuleBehavior,
    pub rule: String,
}

fn permission_editor_paths() -> Result<config::SettingsPaths> {
    config::SettingsPaths::resolve_with_settings(settings_override_argument().as_deref())
}

fn permission_editor_setting_source(
    source: crate::permissions::PermissionRuleSource,
) -> Option<config::SettingSource> {
    match source {
        crate::permissions::PermissionRuleSource::UserSettings => Some(config::SettingSource::User),
        crate::permissions::PermissionRuleSource::ProjectSettings => {
            Some(config::SettingSource::Project)
        }
        crate::permissions::PermissionRuleSource::LocalSettings => {
            Some(config::SettingSource::Local)
        }
        _ => None,
    }
}

/// Whether the `/permissions` detail view may delete a rule from this source.
///
/// codeness only edits `userSettings` / `projectSettings` / `localSettings`
/// (`permissions.ts:1332-1338`); managed, flag, CLI, command and session rules
/// are read-only.
pub fn permission_editor_rule_editable(source: crate::permissions::PermissionRuleSource) -> bool {
    permission_editor_setting_source(source).is_some()
}

fn read_permission_settings_file(path: &std::path::Path) -> Result<serde_json::Value> {
    if !path.is_file() {
        return Ok(serde_json::json!({}));
    }
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read raw settings from {}", path.display()))?;
    if contents.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&contents)
        .with_context(|| format!("Invalid JSON syntax in settings file at {}", path.display()))
}

fn permission_editor_write_rules(
    source: crate::permissions::PermissionRuleSource,
    behavior: crate::permissions::PermissionRuleBehavior,
    rules: Vec<String>,
) -> Result<()> {
    let setting_source = permission_editor_setting_source(source)
        .context("this permission rule source is not editable from the dialog")?;
    let paths = permission_editor_paths()?;
    config::update_settings_for_source(
        &paths,
        setting_source,
        &serde_json::json!({ "permissions": { behavior.as_str(): rules } }),
    )
}

/// Load every editable permission rule, in settings-source order.
pub fn permission_editor_rules() -> Result<Vec<PermissionEditorRule>> {
    let paths = permission_editor_paths()?;
    let enabled = config::enabled_setting_sources();
    let policy = config::local_policy_sources(&paths);
    let sources: Vec<(crate::permissions::PermissionRuleSource, serde_json::Value)> = enabled
        .iter()
        .filter_map(|source| {
            config::settings_for_source(&paths, *source, &policy).map(|settings| {
                (
                    crate::permissions::PermissionRuleSource::from(*source),
                    settings,
                )
            })
        })
        .collect();
    Ok(crate::permissions::permission_rules_for_sources(&sources)
        .into_iter()
        .map(|rule| PermissionEditorRule {
            source: rule.source,
            behavior: rule.behavior,
            rule: rule.rule,
        })
        .collect())
}

/// Append a rule to one behavior bucket of the selected settings source.
pub fn permission_editor_add_rule(
    source: crate::permissions::PermissionRuleSource,
    behavior: crate::permissions::PermissionRuleBehavior,
    rule: &str,
) -> Result<()> {
    let rule = rule.trim();
    if rule.is_empty() {
        bail!("permission rule cannot be empty");
    }
    let paths = permission_editor_paths()?;
    let setting_source = permission_editor_setting_source(source)
        .context("this permission rule source is not editable from the dialog")?;
    let file = match setting_source {
        config::SettingSource::User => paths.user_settings_file(),
        other => paths
            .project_settings_file(other)
            .context("settings source has no file path")?,
    };
    let settings = read_permission_settings_file(&file)?;
    let mut rules: Vec<String> = settings
        .get("permissions")
        .and_then(|permissions| permissions.get(behavior.as_str()))
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !rules.iter().any(|existing| existing == rule) {
        rules.push(rule.to_owned());
    }
    permission_editor_write_rules(source, behavior, rules)
}

/// Remove one rule from the settings file that declared it.
pub fn permission_editor_remove_rule(
    source: crate::permissions::PermissionRuleSource,
    behavior: crate::permissions::PermissionRuleBehavior,
    rule: &str,
) -> Result<()> {
    let setting_source = permission_editor_setting_source(source)
        .context("this permission rule source is not editable from the dialog")?;
    let paths = permission_editor_paths()?;
    let file = match setting_source {
        config::SettingSource::User => paths.user_settings_file(),
        other => paths
            .project_settings_file(other)
            .context("settings source has no file path")?,
    };
    let settings = read_permission_settings_file(&file)?;
    let rules: Vec<String> = settings
        .get("permissions")
        .and_then(|permissions| permissions.get(behavior.as_str()))
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|existing| *existing != rule)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    permission_editor_write_rules(source, behavior, rules)
}

/// One Teleport session row, as `ResumeTask.tsx` renders it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeleportResumeRow {
    pub id: String,
    pub title: String,
    pub repo: String,
    pub updated_at: String,
}

/// The pure half of `ResumeTask`'s loader (`ResumeTask.tsx:55-87`): filter by
/// the detected repository, then sort by `updated_at` newest first.
pub fn teleport_resume_rows(
    sessions: &[crate::teleport::CodeSession],
    repository: Option<&str>,
) -> Vec<TeleportResumeRow> {
    let mut rows: Vec<TeleportResumeRow> = sessions
        .iter()
        .filter(|session| match repository {
            Some(repository) => session
                .repo
                .as_ref()
                .is_some_and(|repo| format!("{}/{}", repo.owner.login, repo.name) == repository),
            None => true,
        })
        .map(|session| TeleportResumeRow {
            id: session.id.clone(),
            title: session.title.clone(),
            repo: session
                .repo
                .as_ref()
                .map(|repo| format!("{}/{}", repo.owner.login, repo.name))
                .unwrap_or_default(),
            updated_at: session.updated_at.clone(),
        })
        .collect();
    rows.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    rows
}

/// Fetch Teleport sessions through the shared transport and map them to rows.
pub fn fetch_teleport_resume_rows() -> Result<Vec<TeleportResumeRow>, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let state = SlashState::resolve(&cwd, None, None).map_err(|error| error.to_string())?;
    let credentials = state
        .credentials
        .as_ref()
        .ok_or_else(|| "Teleport requires a Claude account; run /login".to_owned())?;
    let token = credentials.oauth_token.clone();
    let org = credentials.organization_uuid.clone();
    let client = crate::teleport::TeleportClient::new().map_err(|error| error.to_string())?;
    let base_url = crate::auth::configured_api_base_url().map_err(|error| error.to_string())?;
    let sessions = crate::teleport::fetch_code_sessions(
        &client,
        &base_url,
        token.as_deref(),
        org.as_deref(),
        |_| {},
    )?;
    let repository =
        crate::teleport::detect_current_repository(&crate::teleport::RealGitRunner, &cwd)
            .map(|repository| format!("{}/{}", repository.owner, repository.name));
    Ok(teleport_resume_rows(&sessions, repository.as_deref()))
}

/// Legacy `hasAnthropicApiKeyAuth()`: an Anthropic credential is already usable.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_anthropic_api_key_auth() -> bool {
    if std::env::var("ANTHROPIC_API_KEY").is_ok_and(|value| !value.trim().is_empty()) {
        return true;
    }
    let Ok(path) = rust_config_file_path() else {
        return false;
    };
    let Ok(config) = read_json_object_or_default(&path) else {
        return false;
    };
    config
        .get("providers")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|providers| {
            providers.iter().any(|provider| {
                provider
                    .get("api_format")
                    .and_then(serde_json::Value::as_str)
                    == Some("anthropic")
                    && provider
                        .get("api_key_env")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|name| {
                            std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
                        })
            })
        })
}

/// `/login` reports the real credential state and the exact commands that
/// complete authentication. It never claims a sign-in happened: the browser
/// flow only opens when the user runs `codeness auth login`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn login_text() -> Result<String> {
    let status = crate::auth::inspect()?;
    let mut lines = vec![
        format!("Signed in: {}", if status.logged_in { "yes" } else { "no" }),
        format!("Auth method: {}", status.auth_method),
        format!("API provider: {}", status.api_provider),
        format!(
            "API key source: {}",
            status.api_key_source.as_deref().unwrap_or("none")
        ),
        format!(
            "OAuth token: {}",
            status
                .oauth_token_source
                .as_deref()
                .map(|source| format!("configured via {source}"))
                .unwrap_or_else(|| "not configured".to_owned())
        ),
        format!("Config directory: {}", status.config_dir),
    ];
    if status.logged_in {
        lines.push(if has_anthropic_api_key_auth() {
            "An Anthropic API key is configured; run `codeness auth login --manual` to switch \
             accounts."
                .to_owned()
        } else {
            "To switch accounts, run `codeness auth login --manual` (or point the configured \
             api_key_env at another key) and restart the session."
                .to_owned()
        });
    } else {
        lines.push("Sign in with one of:".to_owned());
        lines.push(
            "  codeness auth login                        (browser OAuth, PKCE + loopback callback)"
                .to_owned(),
        );
        lines.push(
            "  codeness auth login --manual                 (paste an authorization code)"
                .to_owned(),
        );
        lines.push(
            "  codeness auth login --refresh-token <TOKEN>  (headless refresh-token login)"
                .to_owned(),
        );
        lines.push(
            "  export ANTHROPIC_API_KEY=...                (API key authentication)".to_owned(),
        );
    }
    lines.push(
        "Browser sign-in is available: `codeness auth login` opens the OAuth authorize \
         URL and captures the redirect on a loopback listener. Legacy's post-login \
         bookkeeping is not ported (profile/roles fetch, Console API-key creation, \
         `oauthAccount`), so a Console-account login stores a bearer token that never \
         becomes an API key -- use `--refresh-token` or an API key for those accounts."
            .to_owned(),
    );
    Ok(lines.join("\n"))
}

/// Legacy isEnvTruthy at src/utils/envUtils.ts on the real environment.
/// src/commands/login/index.ts:11 gates /login with
/// isEnabled: () => !isEnvTruthy(process.env.DISABLE_LOGIN_COMMAND).
pub fn slash_runtime_env_truthy(name: &str) -> bool {
    crate::config::env_truthy(name)
}

/// Drive the ConsoleOAuthFlow state machine over stdin for /login.
///
/// The state machine is `tty::console_oauth_flow`'s
/// [`flow::ConsoleOAuthDriver`]: every transition (idle → provider_select →
/// custom_config → ready_to_start → waiting/success/error/retry) is the
/// driver's, and [`flow::run_login_dialog`] owns the loop. What stays here is
/// only what legacy keeps in the component's host half — terminal I/O, the
/// browser exchange (`auth::interactive_login`, legacy's `startOAuthFlow`),
/// the custom-endpoint persist (`persistCustomEndpoint`, `:194-235`), and the
/// clipboard write (`:186-190`).
///
/// This replaces a hand-written loop that diverged from legacy on three
/// observable points, all fixed by driving the same machine the tests exercise:
///
/// * a rejected custom-config value now shows the error screen and retries the
///   step (`ConsoleOAuthFlow.tsx:172-183`); the old loop printed the message and
///   then went on reading the next field with the same `status`;
/// * a finished browser login now shows legacy's
///   `Login successful. Press Enter to continue...` screen and its Enter
///   (`:806`); the old loop returned immediately;
/// * a failed exchange now shows `OAuth error: ...` + `Press Enter to retry.` and
///   retries through the driver's `about_to_retry` (`:364-384`, `:143-148`) at
///   `idle` for login mode; the old loop returned `Login failed: ...` at once.
///
/// Two of the driver's states remain unreachable **in production**, and the
/// reason is the seam, not the driver: `auth::interactive_login` blocks until it
/// has an authorization code and owns its `PendingOAuthLogin` internally, so it
/// cannot report `FlowCommand::OpenUrl`/`WaitingForCode` and cannot accept a
/// `FlowCommand::SubmitManualCode`. `exchange_manual_code` below therefore
/// returns the error that records the gap instead of pretending to exchange.
/// Closing it means splitting `auth::manual_login_capture` into a "begin" half
/// that returns `(PendingOAuthLogin, authorize_url)` and a "finish" half that
/// takes the code — the same split `submit_manual_authorization_code` already
/// assumes (`rust/auth.rs:1775-1819`).
pub fn run_console_login(state: &crate::commands::SlashState) -> Result<String> {
    use crate::tty::console_oauth_flow as flow;
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        bail!("/login requires an interactive terminal: stdin is not a TTY");
    }
    let _ = state;
    // The prompt is printed by the host, exactly like `flow::LoginDialogHost`'s
    // `read_line` documents.
    let mut read_line = |prompt: &str| -> std::result::Result<Option<String>, String> {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        if !std::io::stdin().is_terminal() {
            return Ok(None);
        }
        let mut buffer = String::new();
        let read = {
            use std::io::BufRead;
            std::io::stdin().lock().read_line(&mut buffer)
        };
        match read {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(buffer)),
            Err(error) => Err(error.to_string()),
        }
    };
    let mut print_line = |line: &str| println!("{line}");
    // `FlowCommand::StartBrowserLogin`: legacy `startOAuth` (`:352-363`) calls
    // the service and installs the tokens itself (`installOAuthTokens`, `:393`).
    let mut start_browser_login = |_request: &flow::BrowserLoginRequest|
     -> std::result::Result<flow::BrowserLoginOutcome, String> {
        Ok(flow::interactive_login_outcome(
            crate::auth::interactive_login(false),
        ))
    };
    // See the doc comment: `interactive_login` cannot yield `WaitingForCode`, so
    // this cannot run today. It reports the missing seam rather than silently
    // succeeding or writing a fake credential.
    let mut exchange_manual_code =
        |_code: &str, _state: &str| -> std::result::Result<flow::ManualCodeOutcome, String> {
            Err(
                "/login cannot exchange a pasted code yet: `auth::interactive_login` \
             blocks until the loopback callback and does not expose its pending \
             PKCE login. Split `auth::manual_login_capture` into begin/finish so \
             the driver's `WaitingForCode`/`SubmitManualCode` states are reachable."
                    .to_owned(),
            )
        };
    // Legacy `persistCustomEndpoint` (`:194-235`) plus the environment mirror
    // (`:202-204`).
    let mut save_custom_provider = |provider: flow::CompatibleApiProvider,
                                    openai_compat_mode: Option<flow::OpenAICompatMode>,
                                    draft: &flow::CustomConfigDraft|
     -> std::result::Result<(), String> {
        let kind = match provider {
            flow::CompatibleApiProvider::Gemini => crate::api::ProviderKind::Gemini,
            flow::CompatibleApiProvider::OpenAI => crate::api::ProviderKind::OpenAiChat,
            flow::CompatibleApiProvider::Anthropic => crate::api::ProviderKind::Anthropic,
        };
        let responses = (provider == flow::CompatibleApiProvider::OpenAI)
            .then_some(openai_compat_mode == Some(flow::OpenAICompatMode::Responses));
        crate::config::save_custom_compatible_provider(
            Some(kind),
            responses,
            &draft.base_url,
            &draft.api_key,
            &draft.model,
        )
        .map_err(|error| error.to_string())?;
        // Legacy mirrors the draft into the process environment
        // (`ConsoleOAuthFlow.tsx:202-204`).
        unsafe {
            std::env::set_var("ANTHROPIC_BASE_URL", draft.base_url.trim());
            std::env::set_var("CODENESS_API_KEY", draft.api_key.trim());
            std::env::set_var("ANTHROPIC_MODEL", draft.model.trim());
        }
        Ok(())
    };
    // Legacy `setClipboard(url)` then `process.stdout.write(raw)` (`:186-190`).
    let mut copy_url = |url: &str| {
        let sequence = crate::tty::clipboard::set_clipboard(url);
        if !sequence.is_empty() {
            print!("{sequence}");
            let _ = std::io::stdout().flush();
        }
    };
    let mut host = flow::LoginDialogHost {
        read_line: &mut read_line,
        print_line: &mut print_line,
        start_browser_login: &mut start_browser_login,
        exchange_manual_code: &mut exchange_manual_code,
        save_custom_provider: &mut save_custom_provider,
        copy_url: &mut copy_url,
    };
    let mut driver = flow::ConsoleOAuthDriver::new(flow::FlowMode::Login, None);
    let outcome = flow::run_login_dialog(&mut driver, &mut host).map_err(anyhow::Error::msg)?;
    Ok(outcome)
}

/// `/logout` removes Rust-persistent credentials. Environment credentials are
/// reported, never modified, matching `codeness auth logout`.
///
/// It also performs the deletion half of legacy `clearAuthRelatedCaches`
/// (`commands/logout/logout.tsx:51-71`), which both logout surfaces call:
/// `clearRemoteManagedSettingsCache` (`remoteManagedSettings/index.ts:391-411`)
/// unlinks `<legacy_home>/remote-settings.json`, and `clearPolicyLimitsCache`
/// (`services/policyLimits/index.ts:595-608`) unlinks
/// `<legacy_home>/policy-limits.json`. Without the second unlink a stale
/// organization-policy cache would survive the account change. Errors are
/// ignored exactly like legacy's empty catches (ENOENT is expected).
pub fn logout_text() -> Result<String> {
    let config_home = config_home_dir()?;
    let oauth_path = config_home.join("oauth.json");
    let removed = oauth_path.is_file();
    if removed {
        std::fs::remove_file(&oauth_path)
            .with_context(|| format!("could not remove {}", oauth_path.display()))?;
    }
    crate::auth::mark_upstream_oauth_logged_out(&config_home)?;
    if let Ok(paths) = config::SettingsPaths::resolve() {
        let remote = crate::remote_settings_sync::settings_path(&paths.legacy_home);
        let _ = crate::remote_settings_sync::delete_settings_file(&remote);
        let policy = crate::policy_limits::cache_path(&paths.legacy_home);
        let _ = crate::policy_limits::delete_cached_file(&policy);
    }
    let mut lines = vec![if removed {
        "Removed Rust OAuth credentials.".to_owned()
    } else {
        "No Rust-persistent credentials are currently managed by CodeNess.".to_owned()
    }];
    lines.push(crate::auth::LOGOUT_COMPLETION_MARKER.to_owned());
    let sources = configured_environment_credentials();
    if !sources.is_empty() {
        lines.push(format!(
            "Environment credentials remain configured in the parent shell: {}",
            sources.join(", ")
        ));
        lines.push("Unset those variables in your shell to complete logout.".to_owned());
    }
    Ok(lines.join("\n"))
}

fn configured_environment_credentials() -> Vec<String> {
    let mut sources = Vec::new();
    for name in [
        "CODENESS_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
        "ANTHROPIC_AUTH_TOKEN",
    ] {
        if std::env::var(name).is_ok_and(|value| !value.trim().is_empty()) {
            sources.push(name.to_owned());
        }
    }
    sources
}

/// Theme settings supported by `/theme`: the legacy picker's seven rows first
/// (same order and labels), then the extended palettes the renderer already
/// resolves. The first seven are also the interactive picker's vocabulary
/// (`theme_picker::THEME_OPTIONS_WITH_AUTO`); the tail is command-only, so
/// `/theme <name>` can select a palette the picker does not list.
pub const THEME_OPTIONS: &[(&str, &str)] = &[
    ("auto", "Auto (match terminal)"),
    ("dark", "Dark mode"),
    ("light", "Light mode"),
    ("dark-daltonized", "Dark mode (colorblind-friendly)"),
    ("light-daltonized", "Light mode (colorblind-friendly)"),
    ("dark-ansi", "Dark mode (ANSI colors only)"),
    ("light-ansi", "Light mode (ANSI colors only)"),
    ("solarized-dark", "Solarized Dark"),
    ("solarized-light", "Solarized Light"),
    ("nord", "Nord"),
    ("eye-care", "Eye Care"),
    ("high-contrast-dark", "High Contrast Dark"),
    ("high-contrast-light", "High Contrast Light"),
];

/// Normalise a `/theme` argument to a persisted setting name.
///
/// The extended palettes come in dark/light pairs, so the family spelling
/// (`solarized`, `high-contrast`) selects the dark variant, matching the
/// renderer's `dark` fallback for unknown names. Exact palette names win
/// unchanged.
pub fn normalize_theme(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    let canonical = match value.as_str() {
        "solarized" => "solarized-dark",
        "high-contrast" => "high-contrast-dark",
        other => other,
    };
    THEME_OPTIONS
        .iter()
        .find(|(name, _)| *name == canonical)
        .map(|(name, _)| (*name).to_owned())
        .with_context(|| {
            format!(
                "unknown theme '{value}'; choose one of {}",
                THEME_OPTIONS
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

/// `/theme` lists the available themes or persists the requested one. The
/// legacy command opens an interactive picker; the Rust CLI takes the theme
/// name directly and reports the same confirmation text.
pub fn theme_text(argument: &str) -> Result<String> {
    let argument = argument.trim();
    let current = config_string("theme").unwrap_or_else(|| "auto".into());
    if argument.is_empty() {
        let mut lines = vec![
            format!("Current theme: {current}"),
            "Available themes:".to_owned(),
        ];
        for (name, label) in THEME_OPTIONS {
            lines.push(format!(
                "  {name} — {label}{}",
                if *name == current.as_str() {
                    " (current)"
                } else {
                    ""
                }
            ));
        }
        lines.push("Use `/theme <name>` to change the theme.".to_owned());
        return Ok(lines.join("\n"));
    }
    if argument.split_whitespace().count() != 1 {
        bail!(
            "usage: /theme [{}]",
            THEME_OPTIONS
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join("|")
        );
    }
    let theme = normalize_theme(argument)?;
    set_config_value("theme", serde_json::Value::String(theme.clone()))?;
    Ok(format!(
        "Theme set to {theme}\nPersisted to the CodeNess configuration; the theme is resolved once when a session's renderer is built, so it takes effect on the next session."
    ))
}

pub fn normalize_editor_mode(value: &str) -> Result<String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "vim" => Ok("vim".to_owned()),
        "" | "normal" | "emacs" => Ok("normal".to_owned()),
        other => bail!("editor mode must be vim or normal (got {other})"),
    }
}

/// `/vim` toggles the editor mode, preserving the legacy confirmation text and
/// the `emacs`-means-`normal` backward compatibility rule.
///
/// Legacy `src/commands/vim/vim.ts:8` is `call: LocalCommandCall = async () => {}`
/// — arity 0, no `argumentHint` — so legacy cannot receive a typed argument at
/// all: `/vim vim` and `/vim normal` were invented surface that turned a bare
/// toggle into an explicit setter. Like [`voice_text`] (and `/mobile`), the
/// refusal is owned here rather than by the generic gate, so it cites its
/// source; `vim` stays in `slash::accepts_arguments` for exactly this reason.
pub fn vim_text(argument: &str) -> Result<String> {
    if !argument.trim().is_empty() {
        bail!(
            "/vim does not accept arguments: legacy /vim is a bare toggle with no options \
             (src/commands/vim/vim.ts:8 takes no parameter)"
        );
    }
    // Legacy's headless surface is the `commandsHeadless` allow-list
    // (`src/main.tsx`), and `/vim` is not on it: a `-p "/vim"` run reaches the
    // unknown-command arm ("Unknown skill: vim") and never loads the handler,
    // so it never writes `editorMode`. Rust dispatches the action regardless
    // (the registration set is another lane's contract), so reproduce the
    // legacy side-effect boundary here: a non-interactive invocation returns
    // the unknown-command text and leaves the config untouched.
    if slash_non_interactive() {
        return Ok("Unknown skill: vim".to_owned());
    }
    let current = normalize_editor_mode(&config_string("editorMode").unwrap_or_default())?;
    let new_mode = if current == "normal" {
        "vim".to_owned()
    } else {
        "normal".to_owned()
    };
    set_config_value("editorMode", serde_json::Value::String(new_mode.clone()))?;
    Ok(format!(
        "Editor mode set to {new_mode}. {}",
        if new_mode == "vim" {
            "Use Escape key to toggle between INSERT and NORMAL modes."
        } else {
            "Using standard (readline) keyboard bindings."
        }
    ))
}

/// Outcome of validating a directory for the workspace, mirroring the legacy
/// `AddDirectoryResult` union.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddDirectoryResult {
    Success {
        absolute_path: std::path::PathBuf,
    },
    EmptyPath,
    PathNotFound {
        directory_path: String,
        absolute_path: std::path::PathBuf,
    },
    NotADirectory {
        directory_path: String,
        absolute_path: std::path::PathBuf,
    },
    AlreadyInWorkingDirectory {
        directory_path: String,
        working_dir: std::path::PathBuf,
    },
}

fn expand_user_path(value: &str) -> std::path::PathBuf {
    let trimmed = value.trim();
    if trimmed == "~" {
        if let Some(home) = crate::config::home_dir() {
            return home;
        }
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = crate::config::home_dir() {
            return home.join(rest);
        }
    }
    std::path::PathBuf::from(trimmed)
}

/// Resolve a path against the working directory and remove `.`/`..` segments
/// without touching the filesystem, so `/foo` and `/foo/` share one key.
pub(crate) fn lexical_absolute(path: &std::path::Path) -> std::path::PathBuf {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Normalized comparison key for one path form. On Windows this strips the
/// verbatim (`\\?\`) prefix that `canonicalize` adds and folds case, so a
/// canonical path and a lexically resolved path still compare equal.
fn comparison_key(path: &std::path::Path) -> String {
    if cfg!(windows) {
        let text = path.to_string_lossy().replace('/', "\\");
        let text = if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
            format!("\\\\{rest}")
        } else if let Some(rest) = text.strip_prefix("\\\\?\\") {
            rest.to_owned()
        } else {
            text
        };
        text.to_ascii_lowercase()
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// Every comparison key for a path: the lexical form and, when the filesystem
/// can resolve it, the canonical form. Short (8.3) names and symlinked temp
/// directories therefore still match their working-directory root.
fn comparison_keys(path: &std::path::Path) -> Vec<String> {
    let lexical = lexical_absolute(path);
    let mut keys = vec![comparison_key(&lexical)];
    if let Ok(canonical) = path.canonicalize() {
        keys.push(comparison_key(&canonical));
    }
    if let Ok(canonical) = lexical.canonicalize() {
        keys.push(comparison_key(&canonical));
    }
    keys.sort();
    keys.dedup();
    keys
}

fn path_is_within(path: &std::path::Path, root: &std::path::Path) -> bool {
    // `comparison_key` keeps the host separator (`\` on Windows after its
    // normalisation, `/` elsewhere), so the boundary check must use the same
    // one; a hard-coded backslash made every nested directory on Unix look
    // outside its working directory.
    let separator = std::path::MAIN_SEPARATOR as u8;
    let roots = comparison_keys(root);
    comparison_keys(path).iter().any(|candidate| {
        roots.iter().any(|root| {
            if candidate == root {
                return true;
            }
            candidate.starts_with(root)
                && (root.as_bytes().last() == Some(&separator)
                    || candidate.as_bytes().get(root.len()) == Some(&separator))
        })
    })
}

/// Mirror `validateDirectoryForWorkspace`: existence, directory-ness, and
/// containment in an already-accessible working directory.
pub fn validate_directory_for_workspace(
    directory_path: &str,
    working_dirs: &[std::path::PathBuf],
) -> AddDirectoryResult {
    let trimmed = directory_path.trim();
    if trimmed.is_empty() {
        return AddDirectoryResult::EmptyPath;
    }
    let absolute_path = lexical_absolute(&expand_user_path(trimmed));
    match std::fs::metadata(&absolute_path) {
        Ok(metadata) if !metadata.is_dir() => {
            return AddDirectoryResult::NotADirectory {
                directory_path: trimmed.to_owned(),
                absolute_path,
            };
        }
        Ok(_) => {}
        // ENOENT/ENOTDIR/EACCES/EPERM all mean "not usable" in the legacy
        // implementation; anything else is still reported as not found so an
        // inaccessible configured directory cannot abort the command.
        Err(_) => {
            return AddDirectoryResult::PathNotFound {
                directory_path: trimmed.to_owned(),
                absolute_path,
            };
        }
    }
    let canonical = absolute_path
        .canonicalize()
        .unwrap_or_else(|_| absolute_path.clone());
    for working_dir in working_dirs {
        if path_is_within(&absolute_path, working_dir) {
            return AddDirectoryResult::AlreadyInWorkingDirectory {
                directory_path: trimmed.to_owned(),
                working_dir: working_dir.clone(),
            };
        }
    }
    AddDirectoryResult::Success {
        absolute_path: canonical,
    }
}

pub fn add_dir_help_message(result: &AddDirectoryResult) -> String {
    match result {
        AddDirectoryResult::EmptyPath => "Please provide a directory path.".to_owned(),
        AddDirectoryResult::PathNotFound { absolute_path, .. } => {
            format!("Path {} was not found.", absolute_path.display())
        }
        AddDirectoryResult::NotADirectory {
            directory_path,
            absolute_path,
        } => {
            let parent = absolute_path
                .parent()
                .map(|parent| parent.display().to_string())
                .unwrap_or_default();
            format!(
                "{directory_path} is not a directory. Did you mean to add the parent directory {parent}?"
            )
        }
        AddDirectoryResult::AlreadyInWorkingDirectory {
            directory_path,
            working_dir,
        } => format!(
            "{directory_path} is already accessible within the existing working directory {}.",
            working_dir.display()
        ),
        AddDirectoryResult::Success { absolute_path } => {
            format!("Added {} as a working directory.", absolute_path.display())
        }
    }
}

fn settings_sources(project: &std::path::Path) -> Vec<std::path::PathBuf> {
    vec![
        project.join(".codeness/settings.local.json"),
        project.join(".codeness/settings.json"),
        project.join(".claude/settings.local.json"),
        project.join(".claude/settings.json"),
    ]
}

/// Directories already granted through settings (`permissions.additionalDirectories`).
pub fn configured_additional_directories(project: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut directories = Vec::new();
    for path in settings_sources(project) {
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
            continue;
        };
        let Some(entries) = value
            .get("permissions")
            .and_then(|permissions| permissions.get("additionalDirectories"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for entry in entries {
            if let Some(entry) = entry.as_str().filter(|entry| !entry.trim().is_empty()) {
                let directory = lexical_absolute(&expand_user_path(entry));
                if !directories.contains(&directory) {
                    directories.push(directory);
                }
            }
        }
    }
    directories
}

pub(crate) fn persist_additional_directory(
    project: &std::path::Path,
    directory: &std::path::Path,
) -> Result<()> {
    let path = project.join(".codeness/settings.local.json");
    crate::config::update_global_config(&path, &serde_json::json!({}), None, |value| {
        let root = value
            .as_object_mut()
            .context("settings must be a JSON object")?;
        let permissions = root
            .entry("permissions".to_owned())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        let permissions = permissions
            .as_object_mut()
            .context("settings permissions must be an object")?;
        let directories = permissions
            .entry("additionalDirectories".to_owned())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()));
        let directories = directories
            .as_array_mut()
            .context("additionalDirectories must be an array")?;
        let text = directory.to_string_lossy().into_owned();
        if !directories
            .iter()
            .any(|entry| entry.as_str() == Some(text.as_str()))
        {
            directories.push(serde_json::Value::String(text));
        }
        Ok(())
    })
}

/// Remove one workspace directory from the project-local settings files.
///
/// Checked-in project settings are deliberately left untouched: this dialog
/// only adds directories to `.codeness/settings.local.json`, and codeness's Remove
/// action is a session/context removal rather than an edit to shared project
/// policy. Entries are compared through `comparison_keys`, which folds Windows
/// case and canonical paths, so a relative entry still matches the absolute
/// path the dialog shows.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn remove_additional_directory(
    project: &std::path::Path,
    directory: &std::path::Path,
) -> Result<bool> {
    let target_keys = comparison_keys(directory);
    let mut removed = false;
    for path in settings_sources(project).into_iter().filter(|path| {
        path.ends_with(".codeness/settings.local.json")
            || path.ends_with(".claude/settings.local.json")
    }) {
        if !path.is_file() {
            continue;
        }
        let changed =
            crate::config::update_global_config(&path, &serde_json::json!({}), None, |value| {
                let Some(directories) = value
                    .get_mut("permissions")
                    .and_then(|permissions| permissions.get_mut("additionalDirectories"))
                    .and_then(serde_json::Value::as_array_mut)
                else {
                    return Ok(false);
                };
                let before = directories.len();
                directories.retain(|entry| {
                    let Some(entry) = entry.as_str() else {
                        return true;
                    };
                    let keys = comparison_keys(&lexical_absolute(&expand_user_path(entry)));
                    !keys.iter().any(|key| target_keys.contains(key))
                });
                Ok(directories.len() != before)
            })?;
        removed |= changed;
    }
    Ok(removed)
}

/// `/add-dir <path> [--remember]` validates and grants a working directory.
///
/// Legacy `src/commands/add-dir/add-dir.tsx:66` is
/// `const directoryPath = (args ?? '').trim()` — the *whole* argument string is
/// the path, and the module's `argumentHint` is `'<path>'` (`index.ts`). It has
/// no flag vocabulary: the "remember" choice is a checkbox in the interactive
/// `AddWorkspaceDirectory` form (`add-dir.tsx:70`
/// `handleAddDirectory(path, remember = false)`), so legacy never parses
/// `--remember` out of the command line (`.tmp-slash-probe2/arity-out.json`).
/// `--remember` is therefore a **Rust extension**, and it is load-bearing here:
/// a non-interactive front end cannot render that checkbox, and session-scoped
/// granting needs a runtime add-root hook the Rust workspace does not expose.
/// It is named as an extension in the usage text rather than presented as legacy
/// syntax. `--save`, a second spelling for the same extension with no legacy
/// basis at all, was dropped as pure invented surface.
pub fn add_dir_text(argument: &str) -> Result<String> {
    // Legacy treats the entire remainder of the command line as one path, so an
    // unquoted path containing a space (`/add-dir C:\My Documents`) names a
    // single directory. The old parser split on whitespace and rejected the
    // second token, which diverged; the `--remember` extension is now lifted out
    // and whatever is left is the path, trimmed exactly as legacy trims it.
    let mut remember = false;
    let mut target = String::new();
    for token in argument.split_whitespace() {
        match token {
            "--remember" => remember = true,
            value if value.starts_with('-') => bail!("unknown /add-dir option: {value}"),
            value => {
                if !target.is_empty() {
                    target.push(' ');
                }
                target.push_str(value);
            }
        }
    }
    let Some(target) = (!target.trim().is_empty()).then_some(target.trim().to_owned()) else {
        bail!(
            "usage: /add-dir <directory> [--remember] (--remember is a Rust extension: legacy asks in a dialog)"
        );
    };
    let project = std::env::current_dir()?;
    let mut working_dirs = vec![lexical_absolute(&project)];
    working_dirs.extend(configured_additional_directories(&project));
    let absolute_path = match validate_directory_for_workspace(&target, &working_dirs) {
        AddDirectoryResult::Success { absolute_path } => absolute_path,
        other => bail!("{}", add_dir_help_message(&other)),
    };
    if !remember {
        bail!(
            "/add-dir cannot grant session-scoped access: the Rust workspace has no runtime \
             add-root hook yet. Re-run `/add-dir {} --remember` to persist the directory to \
             .codeness/settings.local.json.",
            absolute_path.display()
        );
    }
    match persist_additional_directory(&project, &absolute_path) {
        Ok(()) => Ok(format!(
            "Added {} as a working directory and saved to local settings · /permissions to manage\nSaved to .codeness/settings.local.json (permissions.additionalDirectories); the workspace reads this file when a session starts.",
            absolute_path.display()
        )),
        Err(error) => bail!(
            "could not save {} to .codeness/settings.local.json: {error}",
            absolute_path.display()
        ),
    }
}

/// Legacy `isKeybindingCustomizationEnabled()` is a preview gate that defaults
/// to off for external users; the Rust CLI reads an explicit environment gate.
///
/// Bucket (c) — **no legacy counterpart** for this variable. Legacy consults the
/// GrowthBook flag `tengu_keybinding_customization_release` and no env var
/// (`grep -rn KEYBINDING_CUSTOMIZATION src/` returns only
/// `src/keybindings/loadUserBindings.ts:43`, the flag name itself). With no
/// legacy env truthiness rule to mirror, this stays on the presence helper
/// rather than `config::env_truthy`: there is nothing to diverge from, and the
/// operator contract is "set it to anything but an explicit negative".
pub fn keybinding_customization_enabled() -> bool {
    env_present_and_on("CODENESS_KEYBINDING_CUSTOMIZATION")
}

pub fn keybindings_path() -> Result<std::path::PathBuf> {
    Ok(config_home_dir()?.join("keybindings.json"))
}

/// `/keybindings` writes legacy's full template. The legacy command writes
/// `generateKeybindingsTemplate()` (`src/commands/keybindings/keybindings.ts:27`),
/// which inlines the whole default binding table with the reserved keys
/// filtered out (`src/keybindings/template.ts:40-52`). This used to emit
/// `"bindings": []` on the theory that a populated file would "silently
/// rebind keys" — it would not: the entries are the defaults the CLI already
/// runs, filtered of the non-rebindable ones, so the file documents the
/// surface rather than changing it. Deferring to the generator also means the
/// `/doctor` path and this path cannot drift apart.
pub fn keybindings_template() -> String {
    crate::tty::keybindings::generate_keybindings_template()
}

pub(crate) fn open_in_editor(path: &std::path::Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .context("no editor configured; set $VISUAL or $EDITOR")?;
    let mut parts = editor.split_whitespace();
    let program = parts.next().context("editor command is empty")?;
    let status = std::process::Command::new(program)
        .args(parts)
        .arg(path)
        .status()
        .with_context(|| format!("could not launch {editor}"))?;
    if !status.success() {
        bail!("{editor} exited with {status}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// `openFileInExternalEditor` (`src/utils/editor.ts`)
// ---------------------------------------------------------------------------

/// GUI editors that open in a separate window and can be spawned detached
/// without fighting the TUI for stdin (`editor.ts:20-30`). VS Code forks
/// (cursor, windsurf, codium) are listed explicitly since none contain
/// `code` as a substring.
pub const GUI_EDITORS: &[&str] = &[
    "code",
    "cursor",
    "windsurf",
    "codium",
    "subl",
    "atom",
    "gedit",
    "notepad++",
    "notepad",
];

/// VS Code and its forks use `-g file:line` (`editor.ts:37`).
const VSCODE_FAMILY: &[&str] = &["code", "cursor", "windsurf", "codium"];

/// Editors that accept `+N` as a goto-line argument (`editor.ts:34`). The
/// Windows default (`start /wait notepad`) does not — notepad treats `+42` as
/// a filename. Matched as whole words against the executable's basename, the
/// same rule `\b(vi|vim|...)\b` applies (so `nvim` matches `vim` and
/// `/home/vim/bin/kak` does not).
const PLUS_N_EDITORS: &[&str] = &[
    "vi", "vim", "nvim", "nano", "emacs", "pico", "micro", "helix", "hx",
];

/// The basename of the editor's executable token.
///
/// `basename(editor.split(' ')[0] ?? '')` (`editor.ts:50`): only the first
/// space-separated token, so a multi-word command such as
/// `start /wait notepad` classifies as `start`, never `notepad`.
fn editor_basename(editor: &str) -> &str {
    let first = editor.split(' ').next().unwrap_or("");
    std::path::Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(first)
}

/// `classifyGuiEditor` (`editor.ts:49-52`): the matched GUI family name, or
/// `None` for terminal editors.
///
/// Classification only — the caller spawns the user's actual binary, so
/// `code-insiders` and absolute paths are preserved.
pub fn classify_gui_editor(editor: &str) -> Option<&'static str> {
    let base = editor_basename(editor);
    GUI_EDITORS
        .iter()
        .copied()
        .find(|family| base.contains(family))
}

/// Whole-word `PLUS_N_EDITORS` match against a basename, mirroring
/// `PLUS_N_EDITORS.test(basename(base))` (`editor.ts:129`).
fn supports_plus_n(base: &str) -> bool {
    // JS `\w` is ASCII; split on every other character so `vim.cmd` yields
    // `vim` and `gvim` yields no match (no boundary after the leading `g`).
    let mut token = String::new();
    for character in base.chars().chain(std::iter::once(' ')) {
        if character.is_ascii_alphanumeric() || character == '_' {
            token.push(character);
        } else {
            if PLUS_N_EDITORS.contains(&token.as_str()) {
                return true;
            }
            token.clear();
        }
    }
    false
}

/// Build goto-line argv for a GUI editor (`editor.ts:58-67`):
/// VS Code family uses `-g file:line`, `subl` uses bare `file:line`, and the
/// others do not support goto-line. `line` of 0 is legacy's falsy `!line`.
fn gui_goto_argv(gui_family: &str, file_path: &str, line: Option<u32>) -> Vec<String> {
    match line {
        None | Some(0) => vec![file_path.to_owned()],
        Some(line) if VSCODE_FAMILY.contains(&gui_family) => {
            vec!["-g".to_owned(), format!("{file_path}:{line}")]
        }
        Some(line) if gui_family == "subl" => vec![format!("{file_path}:{line}")],
        Some(_) => vec![file_path.to_owned()],
    }
}

/// `getExternalEditor` (`editor.ts:164-183`), split out from the environment so
/// the priority order is unit-testable: `$VISUAL`, then `$EDITOR`, then the
/// Windows default. Returns `None` when nothing is configured, which is the
/// `openFileInExternalEditor` false arm.
fn resolve_external_editor(
    visual: Option<&str>,
    editor: Option<&str>,
    windows: bool,
) -> Option<String> {
    let configured = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    configured(visual)
        .or_else(|| configured(editor))
        .or_else(|| windows.then(|| "start /wait notepad".to_owned()))
}

fn external_editor_command() -> Option<String> {
    resolve_external_editor(
        std::env::var("VISUAL").ok().as_deref(),
        std::env::var("EDITOR").ok().as_deref(),
        cfg!(windows),
    )
}

/// One fully built external-editor launch: the resolved editor command, whether
/// the GUI arm spawns detached, and the goto argv appended to it.
///
/// This is the seam the tests observe; production turns it into a real process
/// (see [`spawn_editor_invocation`]) — nothing about it is faked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditorInvocation {
    /// The resolved editor command, including its own extra tokens
    /// (`start /wait notepad`, `code --wait`).
    pub(crate) editor: String,
    /// GUI family: spawn detached (stdio ignored, no wait) instead of
    /// blocking on a terminal editor.
    pub(crate) detached: bool,
    /// The goto-line argv appended after the editor command.
    pub(crate) argv: Vec<String>,
}

fn build_editor_invocation(
    editor: &str,
    file_path: &std::path::Path,
    line: Option<u32>,
) -> EditorInvocation {
    let file = file_path.to_string_lossy().into_owned();
    if let Some(family) = classify_gui_editor(editor) {
        return EditorInvocation {
            editor: editor.to_owned(),
            detached: true,
            argv: gui_goto_argv(family, &file, line),
        };
    }
    // Terminal editors: prepend `+N` only for editors known to support it.
    // Test the basename so `/home/vim/bin/kak` does not match `vim`.
    let base = editor.split(' ').next().unwrap_or(editor);
    let mut argv = Vec::new();
    if let Some(line) = line.filter(|line| *line > 0) {
        if supports_plus_n(editor_basename(base)) {
            argv.push(format!("+{line}"));
        }
    }
    argv.push(file);
    EditorInvocation {
        editor: editor.to_owned(),
        detached: false,
        argv,
    }
}

/// A `cmd.exe` invocation carrying `command_line` verbatim.
///
/// Legacy spawns with `shell: true` on win32 so `code.cmd` / `cursor.cmd`
/// / `windsurf.cmd` resolve (CreateProcess cannot execute `.cmd`/`.bat`
/// directly). `raw_arg` is the same shape `prompt_editor.rs` uses: `/S /C`
/// plus one outer-quoted command line, because Rust's normal argument quoting
/// does not survive `cmd.exe`'s own parser.
fn cmd_shell(command_line: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    let mut command =
        std::process::Command::new(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
    command
        .args(["/D", "/V:OFF", "/S", "/C"])
        .raw_arg(format!("\"{command_line}\""));
    command
}

fn quote_arg(argument: &str) -> String {
    format!("\"{argument}\"")
}

fn spawn_editor_invocation(invocation: &EditorInvocation) -> bool {
    let command_line = if invocation.detached {
        // `editor.ts:105-106`: each goto arg is quoted and joined; the editor
        // command itself is spliced verbatim, exactly as legacy does.
        let mut line = invocation.editor.clone();
        for argument in &invocation.argv {
            line.push(' ');
            line.push_str(&quote_arg(argument));
        }
        line
    } else {
        // `editor.ts:139-143`: `+N` stays unquoted, the file path is quoted.
        let mut line = invocation.editor.clone();
        let last = invocation.argv.len().saturating_sub(1);
        for (index, argument) in invocation.argv.iter().enumerate() {
            line.push(' ');
            if index == last {
                line.push_str(&quote_arg(argument));
            } else {
                line.push_str(argument);
            }
        }
        line
    };
    let mut command = cmd_shell(&command_line);
    if invocation.detached {
        // `detached: true, stdio: 'ignore'` and `child.unref()`: the editor
        // opens in a separate window and the TUI stays interactive.
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command.spawn().is_ok()
    } else {
        // Terminal editor: the handoff blocks until the editor exits. Like
        // `spawnSync`, a non-zero exit is not a launch failure; only a spawn
        // error is.
        command
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        command.status().is_ok()
    }
}

fn launch_external_editor(
    editor: Option<String>,
    file_path: &std::path::Path,
    line: Option<u32>,
) -> bool {
    let Some(editor) = editor else {
        return false;
    };
    let invocation = build_editor_invocation(&editor, file_path, line);
    


     
    spawn_editor_invocation(&invocation)
}

/// Launch a file in the user's external editor (`editor.ts:81-162`).
///
/// GUI editors spawn detached with stdio ignored and are never waited on; the
/// VS Code family gets `-g file:line`, `subl` a bare `file:line`. Terminal
/// editors keep the blocking handoff and get `+N` only when the basename is a
/// known `PLUS_N_EDITORS` member. Returns `false` when no editor is
/// configured (or the process cannot be spawned).
pub fn open_file_in_external_editor(path: &std::path::Path, line: Option<u32>) -> bool {
    launch_external_editor(external_editor_command(), path, line)
}






























 

















































































































































































































































 

/// `/keybindings` creates the user keybindings file with an exclusive create
/// (so an existing file is never clobbered) and opens it in `$VISUAL`/`$EDITOR`.
pub fn keybindings_text() -> Result<String> {
    if !keybinding_customization_enabled() {
        return Ok(
            "Keybinding customization is not enabled. This feature is currently in preview."
                .to_owned(),
        );
    }
    let path = keybindings_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut file_exists = false;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write as _;
            file.write_all(keybindings_template().as_bytes())
                .with_context(|| format!("could not write {}", path.display()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => file_exists = true,
        Err(error) => {
            return Err(error).with_context(|| format!("could not create {}", path.display()));
        }
    }
    let prefix = if file_exists { "Opened" } else { "Created" };
    match open_in_editor(&path) {
        Ok(()) => Ok(if file_exists {
            format!("Opened {} in your editor.", path.display())
        } else {
            format!(
                "Created {} with template. Opened in your editor.",
                path.display()
            )
        }),
        Err(error) => Ok(format!(
            "{prefix} {}. Could not open in editor: {error}",
            path.display()
        )),
    }
}

/// Terminals that natively support the CSI u / Kitty keyboard protocol.
pub const NATIVE_CSIU_TERMINALS: &[(&str, &str)] = &[
    ("ghostty", "Ghostty"),
    ("kitty", "Kitty"),
    ("iTerm.app", "iTerm2"),
    ("WezTerm", "WezTerm"),
];

/// Faithful subset of the legacy terminal detection chain
/// (`src/utils/env.ts:143-224`). Every [`env_present_and_on`] site in this function is
/// correct as-is and must NOT be converted to `config::env_truthy`: legacy
/// tests these with a bare `process.env.X` existence check — `env.ts:144`
/// `CURSOR_TRACE_ID`, `:166` `VisualStudioVersion`, `:193-215` the tmux/screen/
/// konsole/kitty/WT/ConEmu chain — and the values are opaque tokens (a Cursor
/// GUID, a VS version like `17.0`, a ConEmu PID) that are never in
/// `{1,true,yes,on}`. The allowlist would regress all of them to never firing.
pub fn detect_terminal() -> Option<String> {
    if env_present_and_on("CURSOR_TRACE_ID") {
        return Some("cursor".to_owned());
    }
    if let Ok(value) = std::env::var("VSCODE_GIT_ASKPASS_MAIN") {
        let lowered = value.to_ascii_lowercase();
        for name in ["cursor", "windsurf", "antigravity"] {
            if lowered.contains(name) {
                return Some(name.to_owned());
            }
        }
    }
    if env_present_and_on("VisualStudioVersion") {
        return Some("visualstudio".to_owned());
    }
    if std::env::var("TERMINAL_EMULATOR").ok().as_deref() == Some("JetBrains-JediTerm") {
        return Some("pycharm".to_owned());
    }
    if let Ok(term) = std::env::var("TERM") {
        if term == "xterm-ghostty" {
            return Some("ghostty".to_owned());
        }
        if term.contains("kitty") {
            return Some("kitty".to_owned());
        }
    }
    if let Ok(program) = std::env::var("TERM_PROGRAM") {
        if !program.is_empty() {
            return Some(program);
        }
    }
    for (name, value) in [
        ("tmux", "TMUX"),
        ("screen", "STY"),
        ("konsole", "KONSOLE_VERSION"),
        ("gnome-terminal", "GNOME_TERMINAL_SERVICE"),
        ("xterm", "XTERM_VERSION"),
        ("vte-based", "VTE_VERSION"),
        ("kitty", "KITTY_WINDOW_ID"),
        ("alacritty", "ALACRITTY_LOG"),
        ("tilix", "TILIX_ID"),
        ("windows-terminal", "WT_SESSION"),
    ] {
        if env_present_and_on(value) {
            return Some(name.to_owned());
        }
    }
    if let Ok(value) = std::env::var("MSYSTEM") {
        if !value.trim().is_empty() {
            return Some(value.to_ascii_lowercase());
        }
    }
    if env_present_and_on("ConEmuANSI")
        || env_present_and_on("ConEmuPID")
        || env_present_and_on("ConEmuTask")
    {
        return Some("conemu".to_owned());
    }
    if let Ok(distro) = std::env::var("WSL_DISTRO_NAME") {
        if !distro.trim().is_empty() {
            return Some(format!("wsl-{distro}"));
        }
    }
    None
}

/// Identify the VS Code-family editor hosting this terminal, including the
/// remote-server markers the legacy implementation looks for.
pub fn detect_editor_family() -> Option<&'static str> {
    let askpass = std::env::var("VSCODE_GIT_ASKPASS_MAIN")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let path = std::env::var("PATH")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let combined = format!("{askpass}\n{path}");
    if combined.contains(".cursor-server") || askpass.contains("cursor") {
        return Some("Cursor");
    }
    if combined.contains(".windsurf-server") || askpass.contains("windsurf") {
        return Some("Windsurf");
    }
    if combined.contains(".vscode-server") || askpass.contains("code") {
        return Some("VSCode");
    }
    None
}

fn vscode_user_keybindings_path(editor: &str) -> Option<std::path::PathBuf> {
    let directory = match editor {
        "Cursor" => "Cursor",
        "Windsurf" => "Windsurf",
        _ => "Code",
    };
    let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from)?;
    Some(base.join(directory).join("User").join("keybindings.json"))
}

/// Strip `//` and `/* */` comments outside string literals so JSONC editor
/// keybinding files can be parsed and rewritten without losing entries.
pub fn strip_jsonc_comments(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(character) = chars.next() {
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => {
                in_string = true;
                output.push(character);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for next in chars.by_ref() {
                        if next == '\n' {
                            output.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    let mut previous = '\0';
                    for next in chars.by_ref() {
                        if previous == '*' && next == '/' {
                            break;
                        }
                        previous = next;
                    }
                }
                _ => output.push(character),
            },
            _ => output.push(character),
        }
    }
    output
}

fn random_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or_default();
    format!("{nanos:08x}")
}

/// Install the VS Code-family Shift+Enter binding, preserving the legacy
/// backup, duplicate-detection, and message contract.
fn install_vscode_shift_enter(editor: &str) -> Result<String> {
    let path = vscode_user_keybindings_path(editor)
        .with_context(|| format!("cannot locate the {editor} user keybindings path"))?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let stripped = strip_jsonc_comments(&existing);
    let mut entries: Vec<serde_json::Value> = if stripped.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&stripped)
            .with_context(|| format!("{} is not a JSON array", path.display()))?
    };
    let already_bound = entries.iter().any(|entry| {
        entry.get("key").and_then(serde_json::Value::as_str) == Some("shift+enter")
            && entry.get("command").and_then(serde_json::Value::as_str)
                == Some("workbench.action.terminal.sendSequence")
            && entry.get("when").and_then(serde_json::Value::as_str) == Some("terminalFocus")
    });
    if already_bound {
        return Ok(format!(
            "Found existing {editor} terminal Shift+Enter key binding. Remove it to continue.\nSee {}",
            path.display()
        ));
    }
    if path.is_file() {
        let backup = path.with_extension(format!("json.{}.bak", random_suffix()));
        if let Err(error) = std::fs::copy(&path, &backup) {
            return Ok(format!(
                "Error backing up existing {editor} terminal keybindings. Bailing out.\nSee {}\nBackup path: {} ({error})",
                path.display(),
                backup.display()
            ));
        }
    }
    entries.push(serde_json::json!({
        "key": "shift+enter",
        "command": "workbench.action.terminal.sendSequence",
        "args": { "text": "\u{001b}\r" },
        "when": "terminalFocus",
    }));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut rendered = crate::json::to_string_pretty_js(&entries, 2)?;
    rendered.push('\n');
    std::fs::write(&path, rendered)
        .with_context(|| format!("could not write {}", path.display()))?;
    set_config_value(
        "shiftEnterKeyBindingInstalled",
        serde_json::Value::Bool(true),
    )?;
    Ok(format!(
        "Installed {editor} terminal Shift+Enter key binding\nSee {}",
        path.display()
    ))
}

fn terminal_setup_status() -> String {
    let terminal = detect_terminal().unwrap_or_else(|| "(undetected)".to_owned());
    let native = NATIVE_CSIU_TERMINALS
        .iter()
        .find(|(name, _)| *name == terminal.as_str())
        .map(|(_, label)| *label);
    let editor = detect_editor_family().unwrap_or("(none)");
    let installed = config_bool("shiftEnterKeyBindingInstalled").unwrap_or(false);
    let path = vscode_user_keybindings_path(editor)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(not applicable)".to_owned());
    format!(
        "Terminal setup status\nterminal: {terminal}\nnative Shift+Enter: {}\nVS Code-family editor: {editor}\nShift+Enter binding installed: {}\nkeybindings path: {path}",
        native.unwrap_or("no"),
        if installed { "yes" } else { "no" },
    )
}

/// `/terminal-setup` mirrors the legacy per-terminal behaviour: native CSI u
/// terminals need no setup, VS Code-family editors get a real keybinding
/// install, and everything else gets the legacy "cannot be run from" message.
pub fn terminal_setup_text(argument: &str) -> Result<String> {
    match argument.trim() {
        "" => {}
        "--status" | "status" => return Ok(terminal_setup_status()),
        value => bail!("usage: /terminal-setup [--status] (unknown option {value})"),
    }
    if let Some(terminal) = detect_terminal() {
        if let Some((_, label)) = NATIVE_CSIU_TERMINALS
            .iter()
            .find(|(name, _)| *name == terminal.as_str())
        {
            return Ok(format!(
                "Shift+Enter is natively supported in {label}.\n\nNo configuration needed. Just use Shift+Enter to add newlines."
            ));
        }
    }
    if let Some(editor) = detect_editor_family() {
        let askpass = std::env::var("VSCODE_GIT_ASKPASS_MAIN").unwrap_or_default();
        if askpass.contains(".vscode-server")
            || askpass.contains(".cursor-server")
            || askpass.contains(".windsurf-server")
        {
            return Ok(format!(
                "Cannot install keybindings from a remote {editor} session.\n\n{editor} keybindings must be installed on your local machine, not the remote server.\n\nTo install the Shift+Enter keybinding:\n1. Open {editor} on your local machine (not connected to remote)\n2. Open the Command Palette and choose \"Preferences: Open Keyboard Shortcuts (JSON)\"\n3. Add this keybinding (the file must be a JSON array):\n\n[\n  {{\n    \"key\": \"shift+enter\",\n    \"command\": \"workbench.action.terminal.sendSequence\",\n    \"args\": {{ \"text\": \"\\u001b\\r\" }},\n    \"when\": \"terminalFocus\"\n  }}\n]"
            ));
        }
        return install_vscode_shift_enter(editor);
    }
    let terminal = detect_terminal().unwrap_or_else(|| "your current terminal".to_owned());
    if terminal == "Apple_Terminal" {
        bail!(
            "Terminal setup for Apple Terminal is not implemented in the Rust CLI; enable \
             \"Use Option as Meta key\" in the Terminal profile and use Option+Enter for newlines"
        );
    }
    let platform_terminals = "    • Windows: Windows Terminal\n";
    Ok(format!(
        "Terminal setup cannot be run from {terminal}.\n\nThis command configures a convenient Shift+Enter shortcut for multi-line prompts.\nNote: You can already use backslash (\\) + return to add newlines.\n\nTo set up the shortcut (optional):\n1. Exit tmux/screen temporarily\n2. Run /terminal-setup directly in one of these terminals:\n{platform_terminals}    • IDE: VSCode, Cursor, Windsurf, Zed\n    • Other: Alacritty\n3. Return to tmux/screen - settings will persist\n\nNote: iTerm2, WezTerm, Ghostty, Kitty, and Warp support Shift+Enter natively."
    ))
}

/// The legacy upgrade target (`upgrade.tsx:26`), handed to `openBrowser`.
pub const UPGRADE_URL: &str = "https://claude.ai/upgrade/max";

/// `$BROWSER`, honouring legacy's truthiness: an empty value counts as unset.
fn browser_env() -> Option<String> {
    std::env::var("BROWSER")
        .ok()
        .filter(|value| !value.is_empty())
}

/// The exact program and arguments a browser launch would use, matching legacy
/// `openBrowser` (`src/utils/browser.ts:39-68`).
///
/// A set `$BROWSER` is tried first, with the URL wrapped in quotes as a single
/// argument (browsers would otherwise treat it as a `file:///` handle), else
/// `rundll32 url,OpenURL <url>`. That is legacy's win32 branch, the only one
/// this Windows-only port keeps; the mac/Linux `open`/`xdg-open` arms are gone.
///
/// An empty `$BROWSER` counts as unset, because legacy tests it for truthiness
/// (`if (browserEnv)` at browser.ts:48) — so the empty-string normalisation
/// lives here, at the decision point, not only at the environment read. That
/// keeps `Some("")` from ever becoming a program name no matter which caller
/// supplies it.
///
/// Split out from `open_browser` so tests can assert the command without
/// spawning anything.
fn browser_command(url: &str, env_browser: Option<&str>) -> (String, Vec<String>) {
    let env_browser = env_browser.filter(|value| !value.is_empty());
    match env_browser {
        Some(browser) => (browser.to_owned(), vec![format!("\"{url}\"")]),
        None => (
            "rundll32".to_owned(),
            vec!["url,OpenURL".to_owned(), url.to_owned()],
        ),
    }
}









 








 









 

#[cfg(test)]
thread_local! {
    // Test-only seam. When armed on the current thread, `open_browser` records
    // the command it would run and reports the given outcome instead of spawning
    // a real browser, so no test can open a window. Thread-local, so parallel
    // tests cannot interfere with each other.
    static BROWSER_PROBE: std::cell::RefCell<Option<BrowserProbe>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Default)]
struct BrowserProbe {
    /// What an armed `open_browser` should report: `true` = launched.
    succeeds: bool,
    /// Every command recorded while armed, in call order.
    calls: Vec<(String, Vec<String>)>,
}

#[cfg(test)]
fn probe_browser_launch(program: &str, args: &[String]) -> Option<bool> {
    BROWSER_PROBE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let probe = slot.as_mut()?;
        probe.calls.push((program.to_owned(), args.to_vec()));
        Some(probe.succeeds)
    })
}

/// Spawn the planned command. In test builds the no-spawn seam replaces the
/// spawn entirely, so a test can never open a real window: an armed probe
/// records the command and reports its verdict, and an unarmed one fails
/// loudly instead of launching.
fn spawn_browser(program: &str, args: &[String]) -> Result<()> {
    #[cfg(test)]
    {
        return match probe_browser_launch(program, args) {
            Some(true) => Ok(()),
            Some(false) => bail!("{program} exited with exit status: 1"),
            None => bail!(
                "test build refuses to launch a real browser ({program} {args:?}); arm the browser probe (arm_browser_probe) instead"
            ),
        };
    }
    








     
    #[cfg(not(test))]
    {
        let status = std::process::Command::new(program)
            .args(args)
            .status()
            .with_context(|| format!("could not launch {program}"))?;
        if !status.success() {
            bail!("{program} exited with {status}");
        }
        Ok(())
    }
}

/// Launch the user's browser with the legacy command shape. Legacy returns
/// false when the program cannot be spawned or exits non-zero; a launch
/// failure is an `Err` here so callers can print the legacy fallback text.
pub(crate) fn open_browser(url: &str) -> Result<()> {
    open_browser_with(url, browser_env().as_deref())
}

/// `openBrowser` with the `$BROWSER` value passed in explicitly
/// (`src/utils/browser.ts:39-68`): validate the URL first, then build the
/// command, then spawn.
///
/// Split out so a test can drive the win32 `$BROWSER`-beats-`rundll32`
/// precedence through the **same** path production uses. Asserting only on
/// [`browser_command`] would leave a regression that dropped `browser_env()`
/// at the call site invisible, and that is the whole divergence this function
/// exists to close. A test build never spawns: [`spawn_browser`] substitutes
/// the recording seam.
fn open_browser_with(url: &str, env_browser: Option<&str>) -> Result<()> {
    validate_browser_url(url)?;
    let (program, args) = browser_command(url, env_browser);
    spawn_browser(&program, &args)
}

/// Legacy `validateUrl` (browser.ts:3-18) with its two verbatim messages.
/// `Ok(())` means the URL may be handed to a browser process. The protocol
/// legacy interpolates keeps its trailing colon (`file:`), which is what
/// `URL.prototype.protocol` reports.
fn validate_browser_url(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| anyhow::anyhow!("Invalid URL format: {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!(
            "Invalid URL protocol: must use http:// or https://, got {}:",
            parsed.scheme()
        );
    }
    Ok(())
}

/// `/upgrade` — legacy `src/commands/upgrade/upgrade.tsx`.
///
/// Legacy `call(onDone, context)` (`upgrade.tsx:9-10`) takes no arguments at
/// all: there is no option surface, and a typed `--open` would be rejected by
/// the dispatcher, not parsed. The flow is: an account already on the highest
/// Max plan is told so (`upgrade.tsx:21-24`); everyone else gets the Max page
/// handed to `openBrowser` and then the interactive `<Login>` (`upgrade.tsx:26-31`,
/// whose starting message is reported verbatim). A failed launch prints the
/// legacy catch text (`upgrade.tsx:32-35`) verbatim. The Rust CLI has no
/// interactive login screen, so a successful launch names the missing renderer
/// instead of claiming the legacy `Login successful` callback.
pub fn upgrade_text(state: &SlashState) -> Result<String> {
    // Local-jsx without `supportsNonInteractive`: legacy drops the command from
    // a headless run, so the piped refusal wording is ours; what matters is
    // that no window opens.
    if state.non_interactive {
        bail!("/upgrade is unavailable in a non-interactive session; it opens a browser window")
    }
    // `availability: ['claude-ai']` (`src/commands/upgrade/index.ts:9`) goes
    // through `meetsAvailabilityRequirement` (`src/commands.ts:429-431`),
    // which requires a claude.ai subscriber; a non-subscriber never sees the
    // command at all.
    if !state.meets_availability(&["claude-ai"]) {
        bail!(
            "/upgrade is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/upgrade/index.ts:9 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    // Legacy `isMax20x` (`upgrade.tsx:15-19`): subscriptionType 'max' and
    // rateLimitTier 'default_claude_max_20x'.
    if state.stored_subscription_type().as_deref() == Some("max")
        && state.stored_account_field("rateLimitTier").as_deref() == Some("default_claude_max_20x")
    {
        return Ok(
            "You are already on the highest Max subscription plan. For additional usage, run /login to switch to an API usage-billed account."
                .to_owned(),
        );
    }
    match open_browser(UPGRADE_URL) {
        Ok(()) => Ok(format!(
            "Starting new login following /upgrade. Exit with Ctrl-C to use existing account.\nThe Rust CLI does not render the legacy Login screen; finish the login in your browser."
        )),
        Err(_) => Ok(format!(
            "Failed to open browser. Please visit {UPGRADE_URL} to upgrade."
        )),
    }
}

const FEEDBACK_REPO_URL: &str = "https://github.com/anthropics/claude-code/issues";

/// Percent-encode for a URL query component.
pub fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char)
            }
            byte => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn feedback_body(description: &str) -> String {
    let terminal = detect_terminal().unwrap_or_else(|| "(undetected)".to_owned());
    format!(
        "### Description\n\n{}\n\n### Environment\n\n- CodeNess version: {}\n- OS: {}\n- Architecture: {}\n- Terminal: {}\n- Working directory: {}\n\n### Notes\n\nOnly the information above is included; no conversation content, files, or credentials are attached.",
        if description.trim().is_empty() {
            "(describe the issue here)"
        } else {
            description.trim()
        },
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        terminal,
        std::env::current_dir()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "(unknown)".to_owned()),
    )
}

/// `/feedback [description]` — legacy `src/commands/feedback/feedback.tsx`.
///
/// Legacy `call(onDone, context, args?)` (`feedback.tsx:21-23`) takes the raw
/// argument string as `initialDescription` (`args || ''`); it parses no
/// options, so a typed `--open` is description text, not a flag. The
/// interactive `<Feedback>` dialog drafts a GitHub issue whose URL this builds
/// with the legacy shape (`title`, `labels=user-reported,bug`, `body`); the
/// done-screen instruction is legacy's (`Feedback.tsx:385-387`).
pub fn feedback_text(argument: &str) -> Result<String> {
    let description = argument;
    let title = feedback_title(description);
    let url = feedback_issue_url(description);
    Ok(format!(
        "Report a CodeNess issue (title: {title}):\n{url}\nPress Enter to open your browser and draft a GitHub issue, or any other key to close."
    ))
}

fn feedback_title(description: &str) -> String {
    if description.trim().is_empty() {
        "Feedback about CodeNess".to_owned()
    } else {
        description.trim().to_owned()
    }
}

pub fn feedback_issue_url(description: &str) -> String {
    format!(
        "{FEEDBACK_REPO_URL}/new?title={}&labels={}&body={}",
        percent_encode(&feedback_title(description)),
        percent_encode("user-reported,bug"),
        percent_encode(&feedback_body(description)),
    )
}

/// One IDE integration discovered from an editor lock file.
#[derive(Clone, Debug, serde::Serialize)]
pub struct IdeLock {
    pub name: String,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub workspace_folders: Vec<String>,
    pub transport: Option<String>,
    pub reachable: Option<bool>,
    pub lock_path: String,
    /// `authToken` from the lockfile, used as the IDE MCP authorization header.
    pub auth_token: Option<String>,
    /// `useWebSocket` picks `ws://…` over `http://…/sse`.
    pub use_websocket: bool,
}

/// Directories that may hold editor lock files, in lookup order.
pub fn ide_lock_directories() -> Vec<std::path::PathBuf> {
    let mut directories = Vec::new();
    if let Ok(home) = config_home_dir() {
        directories.push(home.join("ide"));
    }
    if let Some(home) = crate::config::home_dir() {
        for name in [".codeness", ".claude"] {
            let path = home.join(name).join("ide");
            if !directories.contains(&path) {
                directories.push(path);
            }
        }
    }
    directories
}

/// Scan the lock directories and probe each advertised port so `running` is a
/// real observation rather than a guess.
pub fn discover_ide_locks() -> Vec<IdeLock> {
    let mut locks = Vec::new();
    for directory in ide_lock_directories() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut paths = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("lock"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let Ok(contents) = std::fs::read_to_string(&path) else {
                continue;
            };
            let path_str = path.to_string_lossy().into_owned();
            let parsed_lock =
                crate::ide::read_ide_lockfile(&path_str, &crate::ide::RealIdeFs, cfg!(windows));
            let value: serde_json::Value =
                serde_json::from_str(&contents).unwrap_or(serde_json::Value::Null);
            let name = parsed_lock
                .as_ref()
                .and_then(|info| info.ide_name.clone())
                .or_else(|| {
                    value
                        .get("ideName")
                        .or_else(|| value.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "unknown IDE".to_owned());
            let pid = parsed_lock
                .as_ref()
                .and_then(|info| info.pid)
                .map(|value| value as u32)
                .or_else(|| {
                    value
                        .get("pid")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| value as u32)
                });
            let port = value
                .get("port")
                .and_then(serde_json::Value::as_u64)
                .map(|value| value as u16)
                .or_else(|| {
                    parsed_lock.as_ref().and_then(|info| {
                        if crate::ide::js_number_truthy(info.port) && info.port <= u16::MAX as f64 {
                            Some(info.port as u16)
                        } else {
                            None
                        }
                    })
                })
                .or_else(|| {
                    path.file_stem()
                        .and_then(|value| value.to_str())
                        .and_then(|value| value.parse::<u16>().ok())
                });
            let workspace_folders = parsed_lock
                .as_ref()
                .and_then(|info| info.workspace_folders.as_array())
                .or_else(|| {
                    value
                        .get("workspaceFolders")
                        .and_then(serde_json::Value::as_array)
                })
                .map(|folders| {
                    folders
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let transport = value
                .get("transport")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let reachable = port.map(|port| {
                crate::ide::check_ide_connection(
                    "127.0.0.1",
                    port as f64,
                    150,
                    &crate::ide::RealTcpConnectProbe,
                )
            });
            let auth_token = parsed_lock
                .as_ref()
                .and_then(|info| info.auth_token.as_ref())
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let use_websocket = parsed_lock
                .as_ref()
                .map(|info| info.use_websocket)
                .unwrap_or(false);
            locks.push(IdeLock {
                name,
                pid,
                port,
                workspace_folders,
                transport,
                reachable,
                lock_path: path.display().to_string(),
                auth_token,
                use_websocket,
            });
        }
    }
    locks
}

/// Legacy `/ide open` (`ide.tsx:431-470`): open the project in the selected
/// IDE. The TUI picker is not ported; with one reachable IDE the same `code`
/// launch runs, with none the legacy sentence is returned, and with several
/// the caller gets the list instead of silently choosing one.
fn ide_open_message(
    locks: &[IdeLock],
    target: &str,
    launch: &mut dyn FnMut(&str) -> bool,
) -> String {
    let reachable = locks
        .iter()
        .filter(|lock| lock.reachable == Some(true))
        .collect::<Vec<_>>();
    if reachable.is_empty() {
        return "No IDEs with Claude Code extension detected.".to_owned();
    }
    if reachable.len() > 1 {
        let names = reachable
            .iter()
            .map(|lock| lock.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "Multiple IDEs detected ({names}). Open the project manually, or keep one IDE running."
        );
    }
    let ide = reachable[0];
    let name = ide.name.to_lowercase();
    let vs_code_family =
        name.contains("vscode") || name.contains("cursor") || name.contains("windsurf");
    if vs_code_family {
        if launch("code") {
            format!("Opened project in {}", ide.name)
        } else {
            format!(
                "Failed to open in {}. Try opening manually: {target}",
                ide.name
            )
        }
    } else {
        format!("Please open the project manually in {}: {target}", ide.name)
    }
}

/// The project path every `/ide open` launch targets (`ide.tsx:432-433`).
pub fn ide_target_path() -> String {
    std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| ".".to_owned())
}

/// Legacy's `code <cwd>` launch (`ide.tsx:449-459`).
pub fn ide_launch_project(program: &str, target: &str) -> bool {
    std::process::Command::new(program)
        .arg(target)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Reachable rows for the `/ide open` selector, deduped by port and sorted by
/// name so the highlighted row is stable regardless of lock-file enumeration
/// order (legacy's `detectIDEs` order is the lock scan's, which is not stable
/// across filesystems).
/// The MCP entry bare `/ide` connects to for the selected lockfile port:
/// `http://127.0.0.1:<port>/sse` (or `ws://…` when `useWebSocket`), carrying
/// the lockfile's `authToken`. Legacy's `detectIDEs` builds the same URL
/// (`ide.ts` `detectHostIp` + `useWebSocket`).
pub fn ide_connect_entry(port: u16) -> Option<crate::mcp::McpServerEntry> {
    let lock = discover_ide_locks()
        .into_iter()
        .find(|lock| lock.port == Some(port))?;
    let url = if lock.use_websocket {
        format!("ws://127.0.0.1:{port}")
    } else {
        format!("http://127.0.0.1:{port}/sse")
    };
    let detected = crate::ide::DetectedIdeInfo {
        url,
        name: lock.name,
        workspace_folders: serde_json::json!(lock.workspace_folders),
        port: f64::from(port),
        is_valid: true,
        auth_token: lock.auth_token.map(serde_json::Value::String),
        ide_running_in_windows: false,
    };
    Some(crate::ide::ide_entry_from_detected(&detected))
}

pub fn ide_open_candidates() -> Vec<IdeLock> {
    let mut ports: Vec<Option<u16>> = Vec::new();
    let mut rows = discover_ide_locks()
        .into_iter()
        .filter(|lock| lock.reachable == Some(true))
        .filter(|lock| {
            if ports.contains(&lock.port) {
                false
            } else {
                ports.push(lock.port);
                true
            }
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then(left.port.cmp(&right.port))
    });
    rows
}

/// The message a confirmed `/ide open` row produces (`ide.tsx:444-466`),
/// resolved back to the lock so the caller can pass only a port.
pub fn ide_open_selected_port(port: u16, target: &str) -> String {
    let Some(ide) = discover_ide_locks()
        .into_iter()
        .find(|lock| lock.reachable == Some(true) && lock.port == Some(port))
    else {
        return "No IDEs with Claude Code extension detected.".to_owned();
    };
    let mut launch = |program: &str| ide_launch_project(program, target);
    ide_open_message(std::slice::from_ref(&ide), target, &mut launch)
}

/// `/ide` reports discovered IDE integrations and whether their port answers.
///
/// Legacy `src/commands/ide/ide.tsx:421` is `call(onDone, context, args)` and
/// its only use of `args` is `ide.tsx:431` `if (args?.trim() === 'open')`, with
/// `argumentHint: '[open]'` (`src/commands/ide/index.ts`). So the legacy
/// vocabulary is exactly `open` or nothing — `--open` is not a legacy spelling
/// and was dropped from this parser (`.tmp-slash-probe2/arity-out.json`).
/// `--json` is a Rust extension, not legacy parity: the legacy command renders
/// a React list and has no machine-readable mode, and no legacy flag spelled
/// `--json` reaches it because it only ever compares against `'open'`.
pub fn ide_text(argument: &str) -> Result<String> {
    let mut json = false;
    match argument.trim() {
        "" => {}
        "--json" => json = true,
        "open" => {
            let target = std::env::current_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| ".".to_owned());
            let mut launch = |program: &str| {
                std::process::Command::new(program)
                    .arg(&target)
                    .status()
                    .map(|status| status.success())
                    .unwrap_or(false)
            };
            return Ok(ide_open_message(
                &discover_ide_locks(),
                &target,
                &mut launch,
            ));
        }
        value => bail!("usage: /ide [open] (unknown option {value})"),
    }
    let locks = discover_ide_locks();
    if json {
        return Ok(crate::json::to_string_pretty_js(&locks, 2)?);
    }
    if locks.is_empty() {
        return Ok(format!(
            "No IDE integrations detected.\nSearched:\n{}",
            ide_lock_directories()
                .iter()
                .map(|path| format!("  {}", path.display()))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    let mut lines = vec![format!("IDE integrations ({})", locks.len())];
    for lock in &locks {
        let status = match lock.reachable {
            Some(true) => "connected",
            Some(false) => "not responding",
            None => "unknown",
        };
        lines.push(format!(
            "  {} · {status}{}",
            lock.name,
            lock.port
                .map(|port| format!(" · port {port}"))
                .unwrap_or_default()
        ));
        if let Some(pid) = lock.pid {
            lines.push(format!("    pid: {pid}"));
        }
        if let Some(transport) = &lock.transport {
            lines.push(format!("    transport: {transport}"));
        }
        if !lock.workspace_folders.is_empty() {
            lines.push(format!(
                "    workspace: {}",
                lock.workspace_folders.join(", ")
            ));
        }
        lines.push(format!("    lock: {}", lock.lock_path));
    }
    Ok(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// MCP, plugin, task, cost/statistics, and git-prompt slash handlers.
// ---------------------------------------------------------------------------

/// Files that may declare MCP servers, in lookup order.
pub fn mcp_config_candidates(project: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    if let Some(value) = std::env::var_os("CODENESS_MCP_CONFIG") {
        candidates.push(std::path::PathBuf::from(value));
    }
    candidates.push(project.join(".mcp.json"));
    candidates.push(project.join(".codeness/mcp.json"));
    candidates.push(project.join(".claude/mcp.json"));
    if let Ok(config_dir) = config_home_dir() {
        candidates.push(config_dir.join("mcp.json"));
    }
    candidates
}

/// `/mcp [list|get|add|remove]` over the same config files and helpers the
/// `codeness mcp` subcommands use.
pub fn mcp_slash_text(argument: &str) -> Result<String> {
    let project = std::env::current_dir()?;
    let mut tokens = argument.split_whitespace();
    let action = tokens.next().unwrap_or("list");
    let rest = tokens.map(str::to_owned).collect::<Vec<_>>();
    match action {
        "list" => {
            if !rest.is_empty() {
                bail!("usage: /mcp [list]");
            }
            let mut lines = Vec::new();
            let mut total = 0usize;
            let mut searched = Vec::new();
            // Status comes from the same predicate the connect gate uses, so the
            // listing cannot disagree with what actually gets connected. This is a
            // config scan with no registry in scope, so the only knowable state is
            // the user's own switch -- which is precisely the disabled-vs-lost
            // ambiguity this fixes. `None` for explicit settings because
            // `mcp_slash_text` receives no CLI options.
            let gates = crate::mcp::startup_mcp_gates(None);
            for path in mcp_config_candidates(&project) {
                searched.push(path.clone());
                let Ok(contents) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let value: serde_json::Value = serde_json::from_str(&contents)
                    .with_context(|| format!("invalid MCP config {}", path.display()))?;
                let Some(servers) = value
                    .get("mcpServers")
                    .and_then(serde_json::Value::as_object)
                else {
                    continue;
                };
                let mut pairs = servers.iter().collect::<Vec<_>>();
                pairs.sort_by(|left, right| left.0.cmp(right.0));
                for (name, config) in pairs {
                    total += 1;
                    let kind = config
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("stdio");
                    let detail = config
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .map(|command| {
                            let args = config
                                .get("args")
                                .and_then(serde_json::Value::as_array)
                                .map(|args| {
                                    args.iter()
                                        .filter_map(serde_json::Value::as_str)
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                })
                                .unwrap_or_default();
                            if args.is_empty() {
                                command.to_owned()
                            } else {
                                format!("{command} {args}")
                            }
                        })
                        .or_else(|| {
                            config
                                .get("url")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "<unspecified>".to_owned());
                    let status =
                        crate::mcp::mcp_status_suffix(crate::mcp::mcp_scan_status(name, &gates));
                    lines.push(format!(
                        "{name}{status}\t{kind}\t{detail}\t{}",
                        path.display()
                    ));
                }
            }
            if total == 0 {
                return Ok(format!(
                    "No MCP servers configured.\nSearched:\n{}",
                    searched
                        .iter()
                        .map(|path| format!("  {}", path.display()))
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
            }
            let mut output = vec![format!("MCP servers ({total}):")];
            output.append(&mut lines);
            output.push(String::new());
            output.push(
                "Activate a config with `codeness --mcp-config <path>`; stdio servers are \
                 registered as model tools."
                    .to_owned(),
            );
            Ok(output.join("\n"))
        }
        "get" => {
            let name = rest.first().context("usage: /mcp get <NAME>")?;
            for path in mcp_config_candidates(&project) {
                let Ok(contents) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
                    continue;
                };
                if value
                    .get("mcpServers")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|servers| servers.contains_key(name))
                {
                    return mcp_get_server_text(&path.to_string_lossy(), name);
                }
            }
            bail!("MCP server not found: {name}")
        }
        "add" => {
            let mut args = rest;
            if !args
                .first()
                .is_some_and(|value| value.to_ascii_lowercase().ends_with(".json"))
            {
                args.insert(0, project.join(".mcp.json").to_string_lossy().into_owned());
            }
            mcp_add_server(&args)
        }
        "remove" => {
            if rest.len() == 1 {
                for path in mcp_config_candidates(&project) {
                    let Ok(contents) = std::fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
                        continue;
                    };
                    if value
                        .get("mcpServers")
                        .and_then(serde_json::Value::as_object)
                        .is_some_and(|servers| servers.contains_key(&rest[0]))
                    {
                        return mcp_remove_server(&[
                            path.to_string_lossy().into_owned(),
                            rest[0].clone(),
                        ]);
                    }
                }
                bail!("MCP server not found: {}", rest[0])
            }
            mcp_remove_server(&rest)
        }
        "enable" | "disable" => mcp_toggle_text_at(&project, action, &rest.join(" ")),
        value => bail!(
            "usage: /mcp [list | get <NAME> | add <NAME> -- <COMMAND> [ARGS...] | remove <NAME> | enable [<NAME>|all] | disable [<NAME>|all]] (unknown subcommand {value})"
        ),
    }
}

/// `/mcp enable|disable [NAME|all]` (`src/commands/mcp/mcp.tsx:12-56`): writes
/// the project's `disabledMcpServers` (user servers) or `enabledMcpServers`
/// (the default-disabled builtin) list. Unlike legacy's blind toggle, a named
/// target is set to the requested state and re-running it is a no-op.
/// The startup server entries `/mcp enable|disable` and `/mcp reconnect`
/// resolve against. The live enable path rechecks connection policy before
/// reconnecting the selected entry.
pub(crate) fn mcp_startup_entries(
    project: &std::path::Path,
) -> Result<Vec<crate::mcp::McpServerEntry>> {
    let mut paths = crate::config::SettingsPaths::resolve()?;
    paths.cwd = project.to_path_buf();
    let gates = crate::mcp::resolve_mcp_gates_in(&paths).unwrap_or_default();
    let approval = crate::mcp::resolve_project_mcp_approval_in(&paths).unwrap_or_default();
    Ok(crate::mcp::discover_startup_servers(
        project,
        &approval,
        &[],
        &gates,
    ))
}

pub(crate) struct McpTogglePlan {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub enabling: bool,
    pub changed: Vec<String>,
    pub summary: String,
}

fn mcp_toggle_text_at(project: &std::path::Path, action: &str, argument: &str) -> Result<String> {
    Ok(mcp_toggle_plan_at(project, action, argument)?.summary)
}

/// The config half of `/mcp enable|disable [NAME|all]`
/// (`src/commands/mcp/mcp.tsx:12-56`): resolve the target set, write the
/// project's `disabledMcpServers`/`enabledMcpServers`, and report what
/// changed. The interactive handler applies the live disconnect/reconnect to
/// the returned names.
pub(crate) fn mcp_toggle_plan_at(
    project: &std::path::Path,
    action: &str,
    argument: &str,
) -> Result<McpTogglePlan> {
    let (enabling, participle) = match action {
        "enable" => (true, "enabled"),
        "disable" => (false, "disabled"),
        other => bail!("usage: /mcp enable|disable [NAME] (unknown action {other})"),
    };
    let mut paths = crate::config::SettingsPaths::resolve()?;
    paths.cwd = project.to_path_buf();
    let gates = crate::mcp::resolve_mcp_gates_in(&paths).unwrap_or_default();
    let approval = crate::mcp::resolve_project_mcp_approval_in(&paths).unwrap_or_default();
    let mut names = crate::mcp::discover_startup_servers(project, &approval, &[], &gates)
        .iter()
        .map(|entry| entry.name().to_owned())
        .filter(|name| name != "ide")
        .collect::<Vec<_>>();
    let builtin = crate::computer_use::COMPUTER_USE_MCP_SERVER_NAME;
    if !names.iter().any(|name| name == builtin) {
        names.push(builtin.to_owned());
    }
    let target = argument.trim();
    let all = target.is_empty() || target == "all";
    let selected = if all {
        names
    } else if names.iter().any(|name| name == target) {
        vec![target.to_owned()]
    } else {
        bail!("MCP server \"{target}\" not found")
    };
    let changed = crate::mcp::set_mcp_servers_enabled(&paths, &selected, enabling)?;
    let summary = if all {
        if changed.is_empty() {
            format!("All MCP servers are already {participle}")
        } else {
            format!(
                "{} {} MCP server(s)",
                if enabling { "Enabled" } else { "Disabled" },
                changed.len()
            )
        }
    } else if changed.is_empty() {
        format!("MCP server \"{target}\" already {participle}")
    } else {
        format!("MCP server \"{target}\" {participle}")
    };
    Ok(McpTogglePlan {
        enabling,
        changed,
        summary,
    })
}

fn plugin_help_text() -> String {
    "Plugin commands:\n  /plugin list [--json] [--available]\n  /plugin manage\n  /plugin install <PLUGIN[@MARKETPLACE]>\n  /plugin uninstall <PLUGIN[@MARKETPLACE]>\n  /plugin enable <PLUGIN[@MARKETPLACE]>\n  /plugin disable <PLUGIN[@MARKETPLACE]>\n  /plugin disable --all\n  /plugin validate <path>\n  /plugin marketplace add <PATH> [--name NAME]\n  /plugin marketplace list [--json]\n  /plugin marketplace remove <NAME>\n  /plugin marketplace update [NAME]"
        .to_owned()
}

/// `/plugin` with the legacy subcommand vocabulary, delegating to the same
/// helpers as the `codeness plugin` CLI.
pub fn plugin_slash_text(argument: &str) -> Result<String> {
    let args = argument
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    match args.first().map(String::as_str) {
        None => Ok(plugin_help_text()),
        Some("help" | "--help" | "-h") => Ok(plugin_help_text()),
        Some("list") => {
            if args.iter().any(|value| value == "--available") {
                let json = args.iter().any(|value| value == "--json");
                return plugin_available_text(json);
            }
            let (text, diagnostics, errors) = plugin_listing(&args[1..])?;
            let mut lines = diagnostics;
            if !text.is_empty() {
                lines.push(text);
            }
            if errors > 0 {
                lines.push(format!("(plugin discovery reported {errors} errors)"));
            }
            if lines.is_empty() {
                lines.push("No plugins found.".to_owned());
            }
            Ok(lines.join("\n"))
        }
        Some("install" | "i") => {
            let target = args
                .get(1)
                .context("usage: /plugin install <PLUGIN[@MARKETPLACE]>")?;
            plugin_install_text(std::slice::from_ref(target))
        }
        Some("uninstall" | "remove") => {
            let target = args
                .get(1)
                .context("usage: /plugin uninstall <PLUGIN[@MARKETPLACE]>")?;
            plugin_uninstall_text(std::slice::from_ref(target))
        }
        Some("enable") => {
            let target = args
                .get(1)
                .context("usage: /plugin enable <PLUGIN[@MARKETPLACE]>")?;
            plugin_toggle_text(std::slice::from_ref(target), "enable")
        }
        Some("disable") => {
            if args.get(1).map(String::as_str) == Some("--all") {
                return plugin_toggle_text(&["--all".to_owned()], "disable");
            }
            let target = args
                .get(1)
                .context("usage: /plugin disable <PLUGIN[@MARKETPLACE]>|--all")?;
            plugin_toggle_text(std::slice::from_ref(target), "disable")
        }
        Some("validate") => {
            let target = args.get(1).context("usage: /plugin validate <path>")?;
            plugin_validate_text(target)
        }
        Some("marketplace" | "market") => match args.get(1).map(String::as_str) {
            None | Some("list") => marketplace_list_text(&args[2.min(args.len())..]),
            Some("add") => add_marketplace_text_in(&plugin_config_home()?, &args[2..]),
            Some("remove" | "rm") => {
                let name = args
                    .get(2)
                    .context("usage: /plugin marketplace remove <NAME>")?;
                remove_marketplace_text_in(&plugin_config_home()?, name)
            }
            Some("update") => update_marketplaces_text(args.get(2).map(String::as_str)),
            Some(value) => bail!("unknown marketplace action: {value}"),
        },
        Some("manage") => {
            // Legacy `/plugin manage` opens the Installed tab of
            // `PluginSettings` (`src/commands/plugin/PluginSettings.tsx:919`);
            // text mode lists the same plugins and names the toggle commands.
            let (text, diagnostics, errors) = plugin_listing(&[])?;
            let mut lines = diagnostics;
            if !text.is_empty() {
                lines.push(text);
            }
            if errors > 0 {
                lines.push(format!("(plugin discovery reported {errors} errors)"));
            }
            if lines.is_empty() {
                lines.push("No plugins installed.".to_owned());
            }
            lines.push(
                "Toggle a plugin with /plugin enable <name> or /plugin disable <name>. Run /reload-plugins to apply changes."
                    .to_owned(),
            );
            Ok(lines.join("\n"))
        }
        Some(value) => bail!(
            "unknown /plugin subcommand: {value}\n{}",
            plugin_help_text()
        ),
    }
}

/// `/tasks` lists the Rust background sessions that `codeness task ps` reports.
///
/// Legacy `src/commands/tasks/index.ts` declares no `argumentHint` and its
/// `call(onDone, context)` (`src/commands/tasks/tasks.tsx:5`) is arity 2, so it
/// never receives user text: the dialog is interactive-only
/// (`BackgroundTasksDialog`). A `/tasks --json` flag is therefore invented
/// surface (`.tmp-slash-probe2/arity-out.json`). The JSON listing is kept — it
/// is the only machine-readable view this front end can produce for a command
/// that cannot render a dialog — but it is now labelled a Rust extension in
/// its own error text rather than presented as legacy usage.
pub fn tasks_text(argument: &str) -> Result<String> {
    let mut json = false;
    match argument.trim() {
        "" => {}
        "--json" => json = true,
        value => bail!(
            "usage: /tasks | /tasks --json (unknown option {value})\n\
             note: --json is a Rust extension — legacy /tasks opens an interactive dialog and \
             takes no argument at all; for the same listing without a slash command run \
             `codeness ps`"
        ),
    }
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let registry = crate::lifecycle::BackgroundSessionRegistry::new(&paths.background_dir)?;
    let mut records = Vec::new();
    for record in registry.list()? {
        records.push(registry.refresh(&record.id).unwrap_or(record));
    }
    records.sort_by(|left, right| right.started_at.cmp(&left.started_at));
    if json {
        return Ok(crate::json::to_string_pretty_js(&records, 2)?);
    }
    if records.is_empty() {
        return Ok("No background tasks.".to_owned());
    }
    let mut lines = vec![format!("Background tasks ({})", records.len())];
    for record in &records {
        lines.push(format!(
            "  {} · {:?}{}{}",
            record.id,
            record.state,
            record
                .pid
                .map(|pid| format!(" · pid {pid}"))
                .unwrap_or_default(),
            record
                .exit_code
                .map(|code| format!(" · exit {code}"))
                .unwrap_or_default(),
        ));
        lines.push(format!("    command: {}", record.command.join(" ")));
        if let Some(cwd) = &record.cwd {
            lines.push(format!("    cwd: {cwd}"));
        }
        if let Some(log) = &record.log_path {
            lines.push(format!("    log: {log}"));
        }
        if let Some(error) = &record.error {
            lines.push(format!("    error: {error}"));
        }
        lines.push(format!(
            "    started: {}",
            format_unix_timestamp(record.started_at)
        ));
    }
    Ok(lines.join("\n"))
}

/// Format a Unix timestamp as `YYYY-MM-DD HH:MM:SS` (UTC).
pub fn format_unix_timestamp(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let time = seconds % 86_400;
    let (hour, minute, second) = (time / 3600, (time % 3600) / 60, time % 60);
    // Howard Hinnant's civil-from-days algorithm.
    let shifted = days + 719_468;
    let era = (if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    }) / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Format a millisecond Unix timestamp (the Rust session store's unit).
pub fn format_unix_millis(milliseconds: u64) -> String {
    format_unix_timestamp(milliseconds / 1_000)
}

pub fn format_duration_seconds(total: u64) -> String {
    if total < 60 {
        return format!("{total}s");
    }
    let hours = total / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

/// Count edited lines from the real tool inputs in the session.
///
/// Legacy counts the `+`/`-` lines of the structured patch each write tool
/// builds (`countLinesChanged`, `src/utils/diff.ts:49-79`). Its only call sites
/// are `FileEditTool.ts:531` (the patch of the whole file) and
/// `FileWriteTool.ts:381`/`:405` (old content → new content, or every line of a
/// created file); `NotebookEditTool` never counts, so this port does not count
/// notebook edits either.
///
/// The transcript keeps tool INPUTS, not the pre-edit file, so the closest
/// faithful diff is `old_string` → `new_string` for `Edit`: a ten-line block
/// whose middle line changed now reports 1 added / 1 removed instead of
/// 10 / 10. A `Write` has no previous content in the record and keeps legacy's
/// create branch — every line in `content` counts as added — so a `Write` that
/// overwrote a file still over-counts; the old bytes are not in the session.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn code_change_counts(session: &crate::session::Session) -> (usize, usize) {
    code_change_counts_in(&session.rich_history)
}

fn code_change_counts_in(history: &[crate::api::RichMessage]) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for message in history {
        for block in &message.content {
            let crate::api::ContentBlock::ToolUse(call) = block else {
                continue;
            };
            match call.name.as_str() {
                "Edit" => {
                    let old = call
                        .input
                        .get("old_string")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let new = call
                        .input
                        .get("new_string")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let (edit_added, edit_removed) = line_diff_counts(old, new);
                    added += edit_added;
                    removed += edit_removed;
                }
                "Write" => {
                    added += call
                        .input
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .map_or(0, |value| value.lines().count());
                }
                _ => {}
            }
        }
    }
    (added, removed)
}

/// Split text into diff tokens the way jsdiff's line tokenizer does behind
/// `structuredPatch`: each token carries its own terminator, `\r\n` stays with
/// its line, and the empty token after a final newline is dropped. Keeping the
/// terminator is what makes "add a trailing newline" a real one-line change
/// rather than a no-op.
fn diff_line_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            tokens.push(&text[start..=index]);
            start = index + 1;
        }
    }
    if start < text.len() {
        tokens.push(&text[start..]);
    }
    tokens
}

/// Bound on the LCS table's cell count. A model edit is normally a handful of
/// lines; a 3 000 × 3 000 pair costs nine million comparisons. Past the bound
/// the counts fall back to the common prefix/suffix trim, which is exact for
/// the single-block rewrites that inputs that large actually are.
const MAX_DIFF_CELLS: usize = 9_000_000;

/// Added/removed line counts for an in-memory edit, computed from a longest
/// common subsequence rather than from the two strings' lengths. This is the
/// line-count equivalent of legacy's patch scan: insertions and deletions are
/// `new - common` and `old - common`, exactly the `+`/`-` lines a minimal diff
/// emits, so a one-line change inside a small edit no longer reports the whole
/// block on both sides.
fn line_diff_counts(old: &str, new: &str) -> (usize, usize) {
    let old_tokens = diff_line_tokens(old);
    let new_tokens = diff_line_tokens(new);
    if let Some(cells) = old_tokens.len().checked_mul(new_tokens.len())
        && cells > MAX_DIFF_CELLS
    {
        return trimmed_line_diff_counts(&old_tokens, &new_tokens);
    }
    let common = longest_common_subsequence(&old_tokens, &new_tokens);
    (new_tokens.len() - common, old_tokens.len() - common)
}

fn longest_common_subsequence(left: &[&str], right: &[&str]) -> usize {
    let (short, long) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let mut previous = vec![0usize; short.len() + 1];
    let mut current = vec![0usize; short.len() + 1];
    for long_token in long {
        for (index, short_token) in short.iter().enumerate() {
            current[index + 1] = if short_token == long_token {
                previous[index] + 1
            } else {
                previous[index + 1].max(current[index])
            };
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[short.len()]
}

fn trimmed_line_diff_counts(old: &[&str], new: &[&str]) -> (usize, usize) {
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    (new.len() - prefix - suffix, old.len() - prefix - suffix)
}

/// Legacy `formatCost` (`src/cost-tracker.ts:177-179`):
/// `$` then — when the amount is above half a dollar — `round(cost, 100)` at two
/// decimals, otherwise four. Both halves are load-bearing: `0.04` prints as
/// `$0.0400`, not `$0.04`, and `1.239` prints as `$1.24` because legacy rounds
/// to the cent before the two-decimal format, so a plain `{:.2}` on `1.235`
/// could differ in the last digit from `Math.round(123.5)/100`.
fn format_cost(cost: f64) -> String {
    if cost > 0.5 {
        let rounded = (cost * 100.0).round() / 100.0;
        format!("${rounded:.2}")
    } else {
        format!("${cost:.4}")
    }
}

/// `/cost` in the legacy layout. Provider accounting is process-wide because
/// requests can be made by the main turn and child agents; read the one
/// consistent snapshot rather than reconstructing usage from the session's
/// transcript (which intentionally omits provider metadata).
///
/// Everything else describes ONE conversation: the live session. Legacy reads
/// no session file at all — `formatTotalCost` (`src/cost-tracker.ts:228-244`)
/// prints the process accumulator beside `getTotalLinesAdded()` and friends,
/// which the running turn increments. Sourcing the counts from the session the
/// process is actually running (rather than `latest_for_cwd`) is what keeps a
/// resumed conversation from reporting another record's tool calls.
pub fn cost_text(session: &crate::session::Session) -> String {
    let accounting = crate::api::ProviderAccounting::current();
    // Legacy's wall row is `Date.now() - state.startTime` (`cost-tracker.ts`),
    // i.e. how long THIS process has been running — not the age of the session
    // record. A resumed or re-saved session can be hours old while the process
    // that printed `/cost` is seconds old.
    let started_ms = crate::bootstrap::state::global()
        .lock()
        .map(|state| state.start_time())
        .unwrap_or(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(started_ms);
    let wall_seconds = now_ms.saturating_sub(started_ms) / 1_000;
    render_cost(&CostReportInputs {
        accounting: &accounting,
        unknown_model_cost: crate::api::ProviderAccounting::has_unknown_model_cost(),
        rich_history: &session.rich_history,
        wall_seconds: Some(wall_seconds),
    })
}

/// `/cost` when persistence is disabled: there is no session record, so the
/// code-change counts come from the live rich transcript the turn loop is
/// holding. The wall clock has no session start to subtract from and reports
/// `(unavailable)` rather than inventing a duration; the process-wide money,
/// token usage and API time are still real.
pub fn cost_text_for_transcript(
    _messages: &[crate::api::Message],
    rich_history: &[crate::api::RichMessage],
) -> String {
    let accounting = crate::api::ProviderAccounting::current();
    render_cost(&CostReportInputs {
        accounting: &accounting,
        unknown_model_cost: crate::api::ProviderAccounting::has_unknown_model_cost(),
        rich_history,
        wall_seconds: None,
    })
}

struct CostReportInputs<'a> {
    accounting: &'a crate::api::ProviderAccountingSnapshot,
    unknown_model_cost: bool,
    rich_history: &'a [crate::api::RichMessage],
    /// `None` when the caller holds no session clock; the wall row then says
    /// `(unavailable)` instead of a fabricated `0s`.
    wall_seconds: Option<u64>,
}

fn render_cost(inputs: &CostReportInputs<'_>) -> String {
    let (added, removed) = code_change_counts_in(inputs.rich_history);
    let wall = inputs
        .wall_seconds
        .map(format_duration_seconds)
        .unwrap_or_else(|| "(unavailable)".to_owned());
    // `formatTotalCost` (`src/cost-tracker.ts:228-240`): the caveat is part of
    // the cost string itself, so it appears between the amount and the newline
    // and nowhere else. Legacy gates it on the process-wide latch, not on
    // whether THIS session used an unlisted model.
    let cost_display = format!(
        "{}{}",
        format_cost(inputs.accounting.total_cost_usd),
        if inputs.unknown_model_cost {
            " (costs may be inaccurate due to usage of unknown models)"
        } else {
            ""
        }
    );
    // `formatTotalCost` (`src/cost-tracker.ts:237-243`) ends with the
    // `formatModelUsage()` block, which is a fixed `Usage:` line when no model
    // ran and a `Usage by model:` table otherwise — there is no separate
    // "tool calls across messages" line and no `Model usage:` label.
    format!(
        "Total cost:            {cost_display}\nTotal duration (API):  {}\nTotal duration (wall): {wall}\nTotal code changes:    {added} {} added, {removed} {} removed\n{}",
        format_duration_seconds(inputs.accounting.duration_ms / 1_000),
        if added == 1 { "line" } else { "lines" },
        if removed == 1 { "line" } else { "lines" },
        format_model_usage(&inputs.accounting.models),
    )
}

/// The per-model half of legacy `formatModelUsage` (`src/cost-tracker.ts:181-226`):
/// input, output, cache read, cache write and — only when non-zero — web search
/// requests, then the model's cost. Legacy folds entries through
/// `getCanonicalName` first; this process keys the accumulator by wire model
/// name and has no canonical-name table, so each key gets its own row.
/// Token counts stay exact in the accumulator; legacy `formatNumber` uses
/// `Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1,
/// minimumFractionDigits: 1 })` for values >= 1000 (`src/utils/format.ts:97-130`).
/// Round to one decimal *before* choosing the unit so 999999 promotes to 1.0m.
fn format_compact_number(value: u64) -> String {
    if value < 1_000 {
        return value.to_string();
    }
    let unit = if value >= 1_000_000_000_000 {
        (1_000_000_000_000, "t")
    } else if value >= 999_950_000 {
        (1_000_000_000, "b")
    } else if value >= 999_950 {
        (1_000_000, "m")
    } else {
        (1_000, "k")
    };
    let tenths = value / (unit.0 / 10) + u64::from(value % (unit.0 / 10) >= unit.0 / 20);
    let whole = group_thousands(tenths / 10);
    format!("{whole}.{}{}", tenths % 10, unit.1)
}

fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    let first = digits.len() % 3;
    if first != 0 {
        grouped.push_str(&digits[..first]);
    }
    for (index, triplet) in digits.as_bytes()[first..].chunks(3).enumerate() {
        if first != 0 || index != 0 {
            grouped.push(',');
        }
        grouped.push_str(std::str::from_utf8(triplet).unwrap());
    }
    grouped
}

fn format_model_usage(
    models: &std::collections::BTreeMap<String, crate::api::ModelUsage>,
) -> String {
    // `formatModelUsage` (`src/cost-tracker.ts:181-226`). The empty arm is one
    // fixed line whose label column is 23 wide; every other line pads the
    // `name:` label to 21 columns and then inserts the two-space gutter the
    // usage string itself starts with.
    if models.is_empty() {
        return "Usage:                 0 input, 0 output, 0 cache read, 0 cache write".to_owned();
    }
    let mut rendered = String::from("Usage by model:");
    for (model, usage) in models {
        let web_search = if usage.web_search_requests > 0 {
            format!(
                ", {} web search",
                format_compact_number(usage.web_search_requests)
            )
        } else {
            String::new()
        };
        rendered.push_str(&format!(
            "\n{label:>21}  {} input, {} output, {} cache read, {} cache write{web_search} ({})",
            format_compact_number(usage.input_tokens),
            format_compact_number(usage.output_tokens),
            format_compact_number(usage.cache_read_input_tokens),
            format_compact_number(usage.cache_creation_input_tokens),
            format_cost(usage.cost_usd),
            label = format!("{model}:"),
        ));
    }
    rendered
}

/// `/stats` aggregates the real session store: totals, activity window, and
/// the most frequently used tools in this project.
pub fn stats_text(project: &std::path::Path) -> Result<String> {
    let paths = crate::bootstrap::LifecyclePaths::resolve()?;
    let store = crate::session::SessionStore::new(paths.data_dir)?;
    let summaries = store.list()?;
    let project_key = lexical_absolute(project)
        .to_string_lossy()
        .to_ascii_lowercase();
    let mut total_messages = 0usize;
    let mut total_rich = 0usize;
    let mut total_checkpoints = 0usize;
    let mut earliest: Option<u64> = None;
    let mut latest: Option<u64> = None;
    let mut project_sessions = Vec::new();
    for summary in &summaries {
        total_messages += summary.message_count;
        total_rich += summary.rich_message_count;
        total_checkpoints += summary.checkpoint_count;
        earliest = Some(earliest.map_or(summary.created_at, |value| value.min(summary.created_at)));
        latest = Some(latest.map_or(summary.updated_at, |value| value.max(summary.updated_at)));
        let matches_project = summary.working_directory.as_deref().is_some_and(|value| {
            lexical_absolute(std::path::Path::new(value))
                .to_string_lossy()
                .to_ascii_lowercase()
                == project_key
        });
        if matches_project {
            project_sessions.push(summary.id.clone());
        }
    }
    let mut tools: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for id in project_sessions.iter().take(25) {
        let Ok(session) = store.load(id) else {
            continue;
        };
        for message in &session.rich_history {
            for block in &message.content {
                if let crate::api::ContentBlock::ToolUse(call) = block {
                    *tools.entry(call.name.clone()).or_default() += 1;
                }
            }
        }
    }
    let mut lines = vec![
        "CodeNess usage statistics".to_owned(),
        format!(
            "sessions: {} ({} in this project)",
            summaries.len(),
            project_sessions.len()
        ),
        format!("messages: {total_messages}"),
        format!("rich messages: {total_rich}"),
        format!("checkpoints: {total_checkpoints}"),
    ];
    match (earliest, latest) {
        (Some(earliest), Some(latest)) => {
            lines.push(format!("first session: {}", format_unix_millis(earliest)));
            lines.push(format!("last activity: {}", format_unix_millis(latest)));
        }
        _ => lines.push("activity window: no sessions recorded".to_owned()),
    }
    if tools.is_empty() {
        lines.push("tool calls: none recorded in this project".to_owned());
    } else {
        lines.push("tool calls in this project (most recent 25 sessions):".to_owned());
        let mut tools = tools.into_iter().collect::<Vec<_>>();
        tools.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        for (name, count) in tools {
            lines.push(format!("  {name}: {count}"));
        }
    }

    // The store summary above is Rust-native session data. Legacy `/stats`
    // (`src/commands/stats/stats.tsx` → `components/Stats.tsx:356-512`) renders
    // `aggregateClaudeCodeStats`, whose source is the global `~/.codeness` (or
    // `$CLAUDE_CONFIG_DIR`) projects tree plus `stats-cache.json`. Append that
    // aggregate so `/stats` reports the data legacy computes; the framing above
    // is preserved.
    lines.push(String::new());
    match crate::session::legacy_config_home() {
        Ok(legacy_home) => {
            let legacy_stats = crate::stats_aggregate::aggregate_claude_code_stats(
                &crate::session::legacy_projects_dir(&legacy_home),
                &legacy_home.join(crate::stats_aggregate::STATS_CACHE_FILENAME),
                &crate::stats_aggregate::SystemClock,
            );
            lines.extend(legacy_stats_lines(&legacy_stats));
        }
        Err(_) => lines.push(
            "Claude Code stats (legacy projects): unavailable (cannot locate the legacy config home)"
                .to_owned(),
        ),
    }
    Ok(lines.join("\n"))
}

/// The legacy `/stats` Overview values as text (`Stats.tsx:1129-1188`):
/// favorite model, total tokens, sessions, longest session, active days,
/// streaks, most active day, and peak hour. The heatmap and token chart are the
/// UI half of that screen (§8) and are summarised by the numeric sections here.
fn legacy_stats_lines(stats: &crate::stats_aggregate::ClaudeCodeStats) -> Vec<String> {
    if stats.total_sessions == 0 {
        return vec!["Claude Code stats (legacy projects): no sessions recorded".to_owned()];
    }

    let mut lines = vec![
        "Claude Code stats (legacy projects):".to_owned(),
        format!("  Sessions: {}", stats.total_sessions),
        format!("  Messages: {}", stats.total_messages),
        format!("  Active days: {}/{}", stats.active_days, stats.total_days),
        format!(
            "  Current streak: {} {}",
            stats.streaks.current_streak,
            if stats.streaks.current_streak == 1 {
                "day"
            } else {
                "days"
            }
        ),
        format!(
            "  Longest streak: {} {}",
            stats.streaks.longest_streak,
            if stats.streaks.longest_streak == 1 {
                "day"
            } else {
                "days"
            }
        ),
    ];

    if let Some(session) = &stats.longest_session {
        lines.push(format!(
            "  Longest session: {}",
            format_duration_seconds((session.duration.max(0) as u64) / 1_000)
        ));
    }
    if let Some(day) = &stats.peak_activity_day {
        lines.push(format!("  Most active day: {day}"));
    }
    if let Some(hour) = stats.peak_activity_hour {
        lines.push(format!("  Peak hour: {hour}:00-{}:00", hour + 1));
    }

    // `Stats.tsx:372` orders models by input+output tokens (descending).
    let mut model_entries = stats.model_usage.iter().collect::<Vec<_>>();
    model_entries.sort_by(|left, right| {
        (right.1.input_tokens + right.1.output_tokens)
            .cmp(&(left.1.input_tokens + left.1.output_tokens))
    });
    let total_tokens = model_entries
        .iter()
        .map(|(_, usage)| usage.input_tokens + usage.output_tokens)
        .sum::<u64>();
    if let Some((model, _)) = model_entries.first() {
        lines.push(format!("  Favorite model: {model}"));
    }
    lines.push(format!("  Total tokens: {total_tokens}"));
    if !model_entries.is_empty() {
        lines.push("  Model usage:".to_owned());
        for (model, usage) in model_entries {
            lines.push(format!(
                "    {model}: {} input / {} output tokens",
                usage.input_tokens, usage.output_tokens
            ));
        }
    }

    if !stats.daily_model_tokens.is_empty() {
        lines.push("  Daily tokens:".to_owned());
        for day in &stats.daily_model_tokens {
            let tokens = day
                .tokens_by_model
                .iter()
                .map(|(model, tokens)| format!("{model} {tokens}"))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("    {}: {tokens}", day.date));
        }
    }

    if let Some(first) = &stats.first_session_date {
        lines.push(format!("  First session: {first}"));
    }
    if let Some(last) = &stats.last_session_date {
        lines.push(format!("  Last session: {last}"));
    }

    lines
}

/// `/usage` renders a usage cache when one exists and otherwise states plainly
/// that plan limits are not queried by the Rust CLI, alongside real auth facts.
///
/// `availability: ['claude-ai']` (`src/commands/usage/index.ts:7`) — legacy
/// hides the command from non-subscribers via `meetsAvailabilityRequirement`
/// (`src/commands.ts:429-431`). The gate runs before any output so a
/// non-subscriber gets the refusal, never the cache contents.
pub fn usage_text(state: &SlashState) -> Result<String> {
    if !state.meets_availability(&["claude-ai"]) {
        bail!(
            "/usage is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/usage/index.ts:7 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    let config_dir = config_home_dir()?;
    let status = crate::auth::inspect()?;
    let mut lines = vec![
        format!("Signed in: {}", if status.logged_in { "yes" } else { "no" }),
        format!("Auth method: {}", status.auth_method),
        format!("API provider: {}", status.api_provider),
    ];
    let mut found_cache = false;
    for name in ["usage.json", "limits.json"] {
        let path = config_dir.join(name);
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let value: serde_json::Value = serde_json::from_str(&contents)
            .with_context(|| format!("invalid usage cache {}", path.display()))?;
        found_cache = true;
        lines.push(format!("{}:", path.display()));
        lines.push(crate::json::to_string_pretty_js(&value, 2)?);
    }
    if !found_cache {
        lines.push(
            "Plan usage limits are unavailable: the Rust CLI does not query Claude.ai plan \
             limits, and no usage.json/limits.json cache exists in the config directory."
                .to_owned(),
        );
    }
    Ok(lines.join("\n"))
}

fn command_output(project: &std::path::Path, program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .current_dir(project)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Run a git command the way `executeShellCommandsInPrompt` did: a non-zero
/// exit aborts the command with the legacy failure text.
fn git_output(project: &std::path::Path, command: &[&str]) -> Result<String> {
    match run_git(project, command) {
        Ok(output) => Ok(output.trim().to_owned()),
        Err(error) => bail!(
            "Shell command failed for pattern \"!`{}`\": [Error]\n{error}",
            command.join(" ")
        ),
    }
}

fn default_branch(project: &std::path::Path) -> String {
    if let Some(value) = command_output(
        project,
        "git",
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        if let Some(name) = value.rsplit('/').next().filter(|name| !name.is_empty()) {
            return name.to_owned();
        }
    }
    for candidate in ["main", "master"] {
        if command_output(project, "git", &["rev-parse", "--verify", candidate]).is_some() {
            return candidate.to_owned();
        }
    }
    "main".to_owned()
}

/// Process facts `getAttributionTexts` reads (`src/utils/attribution.ts:52-98`).
/// Split from the settings value so tests can vary both without mutating the
/// shared process environment.
#[derive(Clone)]
struct AttributionEnvironment {
    user_type: Option<String>,
    client_type: String,
    remote_session_id: Option<String>,
    session_ingress_url: Option<String>,
    one_m_context_disabled: bool,
    undercover_env: bool,
}

impl AttributionEnvironment {
    fn from_process() -> Self {
        let truthy = |name: &str| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| crate::config::is_env_truthy(&value))
        };
        Self {
            user_type: std::env::var("USER_TYPE").ok(),
            client_type: if truthy("CLAUDE_CODE_REMOTE") {
                "remote".to_owned()
            } else {
                "local".to_owned()
            },
            remote_session_id: std::env::var("CLAUDE_CODE_REMOTE_SESSION_ID").ok(),
            session_ingress_url: std::env::var("SESSION_INGRESS_URL").ok(),
            one_m_context_disabled: truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
            undercover_env: truthy("CLAUDE_CODE_UNDERCOVER"),
        }
    }
}

/// The merged settings value legacy's `getInitialSettings()` would expose.
/// Failure to resolve or parse degrades to `{}` — the same defaults as a user
/// with no settings, never a hard failure of the commit path.
fn attribution_settings() -> serde_json::Value {
    crate::config::SettingsPaths::resolve()
        .ok()
        .map(|paths| {
            crate::config::load_settings_with_errors(
                &paths,
                &crate::config::SettingSource::ALL,
                &crate::config::PolicySources::default(),
                None,
            )
            .settings
        })
        .unwrap_or_else(|| serde_json::json!({}))
}

fn attribution_inputs<'a>(
    settings: &'a serde_json::Value,
    model: &'a str,
    environment: &'a AttributionEnvironment,
) -> crate::attribution::AttributionInputs<'a> {
    let attribution = settings.get("attribution").filter(|value| !value.is_null());
    crate::attribution::AttributionInputs {
        user_type: environment.user_type.as_deref(),
        client_type: &environment.client_type,
        remote_session_id: environment.remote_session_id.as_deref(),
        session_ingress_url: environment.session_ingress_url.as_deref(),
        cse_shim_enabled: true,
        model,
        repo_class: crate::attribution::RepoClass::Unknown,
        one_m_context_disabled: environment.one_m_context_disabled,
        has_attribution_object: attribution.is_some(),
        attribution_commit: attribution
            .and_then(|value| value.get("commit"))
            .and_then(|value| value.as_str()),
        attribution_pr: attribution
            .and_then(|value| value.get("pr"))
            .and_then(|value| value.as_str()),
        include_co_authored_by: settings
            .get("includeCoAuthoredBy")
            .and_then(|value| value.as_bool()),
        undercover_env: environment.undercover_env,
    }
}

fn attribution_texts_from(
    settings: &serde_json::Value,
    model: &str,
    environment: &AttributionEnvironment,
) -> crate::attribution::AttributionTexts {
    crate::attribution::get_attribution_texts(&attribution_inputs(settings, model, environment))
}

fn resolved_attribution_model(settings: &serde_json::Value, model: Option<&str>) -> String {
    model
        .map(str::to_owned)
        .or_else(|| std::env::var("ANTHROPIC_MODEL").ok())
        .or_else(|| {
            settings
                .get("model")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// The transcript whose stats feed the enhanced PR attribution line, for the
/// session this process is running.
///
/// Legacy reads `getTranscriptPath()` (`sessionStorage.ts:202-205`), which is
/// `join(getProjectDir(getOriginalCwd()), `${getSessionId()}.jsonl`)` — i.e. the
/// path is a function of the PROCESS session id, not of whichever command happens
/// to be dispatching. `rust/main.rs:8050` binds that id
/// (`api::set_process_session_id`) while opening the session, which is before
/// either slash-dispatch site (`:665` print mode, `:783` interactive), so this
/// resolves the same transcript the caller would have threaded in. `None` is
/// therefore not a state here: with persistence off no id is bound and
/// `process_session_id()` mints one lazily (legacy's `randomUUID` analogue,
/// `api.rs:3925-3930`), which points at a transcript that does not exist — and
/// [`crate::session::transcript_stats`] answers the zero pair for an unreadable
/// path, matching `attribution.ts:279-281`'s catch.
///
/// The PATH is `git_operation::session_transcript_path`, the one spelling of
/// "this session's JSONL" in `rust/`, so this stays a reader of the existing
/// layout rather than a third writer of it. The READ is
/// [`crate::session::transcript_stats`], which walks the raw entries with the
/// same `session_jsonl::read_transcript_bounded` byte reader the resume path
/// uses — no second loader.
fn attribution_transcript_path() -> Option<std::path::PathBuf> {
    let paths = crate::bootstrap::LifecyclePaths::resolve().ok()?;
    let cwd = std::env::current_dir().ok()?;
    Some(crate::git_operation::session_transcript_path(
        &paths.data_dir,
        &cwd,
        &crate::api::process_session_id(),
    ))
}

/// The memory-detection env for this command, from the same seams
/// `main.rs:1166`/`:1191` use for the memory prompt (`capture` is private,
/// `prompt_memory.rs:53`, so the six variables are read the same way —
/// `main.rs:1122-1126` documents that as a deliberate reimplementation rather
/// than an accident).
///
/// `transcript_stats` cannot be called without it: the memory leg of the pair
/// runs the real `is_memory_file_access` predicate, which is env-relative. A
/// hand-assembled `MemoryDetectionEnv` here would silently under-count (the
/// trailing-separator trap `session.rs:1324-1329` names), so this goes through
/// `memory_detection_env_for_session`, the one production builder.
pub(crate) fn attribution_memory_env() -> crate::memory_file_detection::MemoryDetectionEnv {
    let paths = crate::config::SettingsPaths::resolve().unwrap_or_else(|_| {
        crate::config::SettingsPaths::from_parts(
            crate::config::codeness_home().unwrap_or_default(),
            crate::session::legacy_config_home().unwrap_or_default(),
            std::env::current_dir().unwrap_or_default(),
            std::path::PathBuf::from("."),
        )
    });
    let read = |name: &str| std::env::var(name).ok();
    let environment = crate::prompt_memory::MemoryEnvironment {
        disable_auto_memory: read("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
        simple: read("CLAUDE_CODE_SIMPLE"),
        remote: read("CLAUDE_CODE_REMOTE"),
        remote_memory_dir: read("CLAUDE_CODE_REMOTE_MEMORY_DIR"),
        path_override: read("CLAUDE_COWORK_MEMORY_PATH_OVERRIDE"),
        extra_guidelines: read("CLAUDE_COWORK_MEMORY_EXTRA_GUIDELINES"),
    };
    let policy = crate::config::local_policy_sources(&paths);
    let merged = crate::config::load_settings_with_errors(
        &paths,
        &crate::config::enabled_setting_sources(),
        &policy,
        None,
    )
    .settings;
    crate::session::memory_detection_env_for_session(
        &paths,
        &environment,
        crate::config::home_dir().as_deref(),
        &policy,
        &merged,
    )
}

/// `getEnhancedPRAttribution` (`src/utils/attribution.ts:297-393`) with the two
/// transcript-derived stats `getTranscriptStats()` (`:251-282`) produces, passed
/// in rather than computed here so this stays a pure formatter call.
///
/// `claude_percent` is DELIBERATELY still `None`. It is the third term of the
/// AND at `:364` and the first interpolation at `:374`, and in an external build
/// it is structurally 0: `getPRAttributionData` (`:195-203`) returns null unless
/// `appState.attribution.fileStates` is populated, and the only thing that
/// populates it — `registerAttributionHooks()`, dynamically imported behind
/// `feature('COMMIT_ATTRIBUTION')` at `setup.ts:350` — is absent from this
/// restored tree (`src/utils/attributionHooks.ts` does not exist) and off where
/// measured (r58-stats' `.lane/probe/feat.ts` → `{"COMMIT_ATTRIBUTION":false}`).
/// Live legacy answered `claude_percent: 0` for all 36 rows of
/// `tests/golden/transcript_stats_oracle.jsonl`, including the rows where the
/// enhanced string did appear. Filling it from the Rust tracker
/// (`tools/file_tools.rs` records modifications with NO feature gate) would
/// therefore emit a non-zero percent where legacy emits `0%` — roster item 4.
/// `has_attribution_data` / `feature_commit_attribution` stay false for the same
/// reason: they only feed the trailer block at `:383`, which the same dead flag
/// gates.
fn enhanced_pr_attribution(
    inputs: &crate::attribution::AttributionInputs<'_>,
    model: &str,
    stats: crate::session::TranscriptStats,
) -> String {
    crate::attribution::get_enhanced_pr_attribution(
        inputs,
        &crate::attribution::EnhancedPrInputs {
            canonical_model: model,
            claude_percent: None,
            prompt_count: stats.prompt_count,
            memory_access_count: stats.memory_access_count,
            is_internal_repo: false,
            has_attribution_data: false,
            feature_commit_attribution: false,
            pr_trailers: None,
        },
    )
}

fn attribution_trailer(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("\n\n{text}")
    }
}

const COMMIT_TEMPLATE: &str = r#"## Context

- Current git status:
@@STATUS@@
- Current git diff (staged and unstaged changes):
@@DIFF@@
- Current branch: @@BRANCH@@
- Recent commits:
@@LOG@@

## Git Safety Protocol

- NEVER update the git config
- NEVER skip hooks (--no-verify, --no-gpg-sign, etc) unless the user explicitly requests it
- CRITICAL: ALWAYS create NEW commits. NEVER use git commit --amend, unless the user explicitly requests it
- Do not commit files that likely contain secrets (.env, credentials.json, etc). Warn the user if they specifically request to commit those files
- If there are no changes to commit (i.e. no untracked files and no modifications), do not create an empty commit
- Never use git commands with the -i flag (like git rebase -i or git add -i) since they require interactive input which is not supported

## Your task

Based on the above changes, create a single git commit:

1. Analyze all staged changes and draft a commit message:
   - Look at the recent commits above to follow this repository's commit message style
   - Summarize the nature of the changes (new feature, enhancement, bug fix, refactoring, test, docs, etc.)
   - Ensure the message accurately reflects the changes and their purpose (i.e. "add" means a wholly new feature, "update" means an enhancement to an existing feature, "fix" means a bug fix, etc.)
   - Draft a concise (1-2 sentences) commit message that focuses on the "why" rather than the "what"

2. Stage relevant files and create the commit using HEREDOC syntax:
```
git commit -m "$(cat <<'EOF'
Commit message here.@@COMMIT_ATTRIBUTION@@
EOF
)"
```

You have the capability to call multiple tools in a single response. Stage and create the commit using a single message. Do not use any other tools or do anything else. Do not send any other text or messages besides these tool calls."#;

/// Both attribution texts for prompt builders outside this module (the Bash
/// tool's git section interpolates *both* fields, `prompt.ts:107/:122/:150`),
/// using the same settings/env axes as `/commit` and `/commit-push-pr`.
pub fn attribution_texts_for_prompt(model: Option<&str>) -> crate::attribution::AttributionTexts {
    let settings = attribution_settings();
    let model = resolved_attribution_model(&settings, model);
    attribution_texts_from(&settings, &model, &AttributionEnvironment::from_process())
}

/// Template rendering with explicit attribution, so the placement can be tested
/// without the user's real settings deciding whether a trailer exists.
fn commit_prompt_with_attribution(
    project: &std::path::Path,
    attribution: &crate::attribution::AttributionTexts,
) -> Result<String> {
    let status = git_output(project, &["status"])?;
    let diff = git_output(project, &["diff", "HEAD"])?;
    let branch = git_output(project, &["branch", "--show-current"])?;
    let log = git_output(project, &["log", "--oneline", "-10"])?;
    Ok(COMMIT_TEMPLATE
        .replace("@@STATUS@@", &status)
        .replace("@@DIFF@@", &diff)
        .replace("@@BRANCH@@", &branch)
        .replace("@@LOG@@", &log)
        .replace(
            "@@COMMIT_ATTRIBUTION@@",
            &attribution_trailer(&attribution.commit),
        ))
}

/// `/commit` inlines real `git status`/`diff`/`branch`/`log` output, replacing
/// the legacy `!`command`` substitution with an equivalent local execution.
/// The trailer comes from `getAttributionTexts` (`src/utils/attribution.ts:52-98`).
pub fn commit_prompt(project: &std::path::Path, model: Option<&str>) -> Result<String> {
    let settings = attribution_settings();
    let model = resolved_attribution_model(&settings, model);
    let attribution =
        attribution_texts_from(&settings, &model, &AttributionEnvironment::from_process());
    commit_prompt_with_attribution(project, &attribution)
}

const COMMIT_PUSH_PR_TEMPLATE: &str = r#"## Context

- `SAFEUSER`: @@SAFEUSER@@
- `whoami`: @@WHOAMI@@
- `git status`:
@@STATUS@@
- `git diff HEAD`:
@@DIFF@@
- `git branch --show-current`: @@BRANCH@@
- `git diff @@DEFAULT_BRANCH@@...HEAD`:
@@BASE_DIFF@@
- `gh pr view --json number`:
@@PR@@

## Git Safety Protocol

- NEVER update the git config
- NEVER run destructive/irreversible git commands (like push --force, hard reset, etc) unless the user explicitly requests them
- NEVER skip hooks (--no-verify, --no-gpg-sign, etc) unless the user explicitly requests it
- NEVER run force push to main/master, warn the user if they request it
- Do not commit files that likely contain secrets (.env, credentials.json, etc)
- Never use git commands with the -i flag (like git rebase -i or git add -i) since they require interactive input which is not supported

## Your task

Analyze all changes that will be included in the pull request, making sure to look at all relevant commits (NOT just the latest commit, but ALL commits that will be included in the pull request from the git diff @@DEFAULT_BRANCH@@...HEAD output above).

Based on the above changes:
1. Create a new branch if on @@DEFAULT_BRANCH@@ (use SAFEUSER from context above for the branch name prefix, falling back to whoami if SAFEUSER is empty, e.g., `username/feature-name`)
2. Create a single commit with an appropriate message using heredoc syntax@@COMMIT_HINT@@:
```
git commit -m "$(cat <<'EOF'
Commit message here.@@COMMIT_ATTRIBUTION@@
EOF
)"
```
3. Push the branch to origin
4. If a PR already exists for this branch (check the gh pr view output above), update the PR title and body using `gh pr edit` to reflect the current diff. Otherwise, create a pull request using `gh pr create` with heredoc syntax for the body.
   - IMPORTANT: Keep PR titles short (under 70 characters). Use the body for details.
```
gh pr create --title "Short, descriptive title" --body "$(cat <<'EOF'
## Summary
<1-3 bullet points>

## Test plan
[Bulleted markdown checklist of TODOs for testing the pull request...]@@PR_ATTRIBUTION@@
EOF
)"
```

You have the capability to call multiple tools in a single response. You MUST do all of the above in a single message.

Return the PR URL when you're done, so the user can see it."#;

/// `/commit-push-pr` inlines the real git/gh context the legacy prompt
/// gathered through shell substitution.
fn commit_push_pr_prompt_with_attribution(
    project: &std::path::Path,
    arguments: &str,
    attribution: &crate::attribution::AttributionTexts,
    pr_attribution: &str,
) -> Result<String> {
    let status = git_output(project, &["status"])?;
    let diff = git_output(project, &["diff", "HEAD"])?;
    let branch = git_output(project, &["branch", "--show-current"])?;
    let default = default_branch(project);
    let base_diff = git_output(project, &["diff", &format!("{default}...HEAD")])?;
    let pull_request = command_output(project, "gh", &["pr", "view", "--json", "number"])
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "(no pull request found for this branch)".to_owned());
    let safe_user = std::env::var("SAFEUSER").unwrap_or_default();
    let whoami = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let commit_hint = if attribution.commit.is_empty() {
        ""
    } else {
        ", ending with the attribution text shown in the example below"
    };
    let mut prompt = COMMIT_PUSH_PR_TEMPLATE
        .replace("@@SAFEUSER@@", &safe_user)
        .replace("@@WHOAMI@@", &whoami)
        .replace("@@STATUS@@", &status)
        .replace("@@DIFF@@", &diff)
        .replace("@@BRANCH@@", &branch)
        .replace("@@BASE_DIFF@@", &base_diff)
        .replace("@@PR@@", &pull_request)
        .replace("@@DEFAULT_BRANCH@@", &default)
        .replace("@@COMMIT_HINT@@", commit_hint)
        .replace(
            "@@COMMIT_ATTRIBUTION@@",
            &attribution_trailer(&attribution.commit),
        )
        .replace("@@PR_ATTRIBUTION@@", &attribution_trailer(pr_attribution));
    let extra = arguments.trim();
    if !extra.is_empty() {
        prompt.push_str("\n\n## Additional instructions from user\n\n");
        prompt.push_str(extra);
    }
    Ok(prompt)
}

pub fn commit_push_pr_prompt(
    project: &std::path::Path,
    arguments: &str,
    model: Option<&str>,
) -> Result<String> {
    let settings = attribution_settings();
    let model = resolved_attribution_model(&settings, model);
    let environment = AttributionEnvironment::from_process();
    let inputs = attribution_inputs(&settings, &model, &environment);
    let attribution = crate::attribution::get_attribution_texts(&inputs);
    // Legacy's transcript read happens INSIDE `getEnhancedPRAttribution`, after
    // the custom-`pr` and `includeCoAuthoredBy: false` short-circuits at
    // `attribution.ts:319-326` return early (`:344-347` is where the read sits,
    // in the `Promise.all`). Rust's `get_enhanced_pr_attribution` performs those
    // returns internally, so the read is gated here to the same condition —
    // otherwise a custom-`pr` run would pay transcript I/O on a path legacy never
    // touches. An empty custom `pr` is skipped, not returned, matching `:319-321`'s
    // truthiness test.
    let custom_pr_short_circuits = inputs.attribution_pr.is_some_and(|value| !value.is_empty())
        || inputs.include_co_authored_by == Some(false);
    let stats = match attribution_transcript_path() {
        Some(path) if !custom_pr_short_circuits => {
            crate::session::transcript_stats(&path, &attribution_memory_env())
        }
        _ => crate::session::TranscriptStats::default(),
    };
    let pr_attribution = enhanced_pr_attribution(&inputs, &model, stats);
    commit_push_pr_prompt_with_attribution(project, arguments, &attribution, &pr_attribution)
}

// ---------------------------------------------------------------------------
// Wave: slash commands that were absent from the Rust registry.
//
// Each handler below mirrors one legacy command module. Class A commands
// perform the whole legacy behaviour offline. Class B commands run the real
// local side effect (browser launch, binary install, OAuth HTTP request) and,
// where the boundary cannot succeed, print the legacy text and return an error
// so the process exits non-zero. Class C commands keep an explicit gap and name
// the legacy infrastructure that has no Rust equivalent.
//
// Every handler takes an explicit `SlashState`: directories, the active
// session, the resolved model, the credential facts and the build gates. None
// of them reach for `std::env` behind a test's back, so a test can point a
// command at a throwaway directory and a fake credential without racing other
// tests over process-wide state.
// ---------------------------------------------------------------------------

/// Directories and session facts one slash command is allowed to touch.
#[derive(Clone, Debug)]
pub struct SlashState {
    /// The working directory the command runs in.
    pub project: std::path::PathBuf,
    /// The Rust configuration home (`~/.codeness`).
    pub config_home: std::path::PathBuf,
    /// The Rust-native session/transcript data directory.
    pub data_dir: std::path::PathBuf,
    /// The active session id, when one exists. Legacy resolves the transcript
    /// path from `getSessionId()`, so the caller supplies it rather than the
    /// handler guessing from the process cwd.
    pub session_id: Option<String>,
    /// The model the session is running, as the front end resolved it
    /// (`--model` first, then `ANTHROPIC_MODEL`, then settings).
    pub model_override: Option<String>,
    /// A claude.ai OAuth bearer. Legacy gates the subscription commands on
    /// `isClaudeAISubscriber()`, which for this CLI is "holds a claude.ai
    /// token"; the caller resolves it once.
    pub credentials: Option<SlashCredentials>,
    /// The build/environment gates these commands branch on.
    pub gates: SlashGates,
    /// Where `/heapdump` writes. Legacy uses `getDesktopPath()`; `resolve`
    /// prefers `CODENESS_HEAPDUMP_DIR`, then the desktop, then the data home.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub dump_dir: std::path::PathBuf,
    /// Where `/install` puts the binary, mirroring `codeness install`'s
    /// `CODENESS_INSTALL_DIR` override. `None` means the default `~/.local/bin`.
    pub install_dir: Option<std::path::PathBuf>,
    /// Legacy `isTeammate()` (`src/utils/teammate.ts`): this process was
    /// spawned as a swarm teammate, so it does not own its own color.
    pub teammate: bool,
    /// Whether the command is running without a terminal. Legacy drops every
    /// command with `supportsNonInteractive: false` in this mode.
    pub non_interactive: bool,
    /// `getChromeFlagOverride()` (`src/bootstrap/state.ts:1247-1253`): the
    /// explicit `--chrome` / `--no-chrome` value threaded into this session.
    /// `Some(false)` (`--no-chrome`) forces the explicit Chrome setup off even
    /// when config or `CLAUDE_CODE_ENABLE_CFC` would enable it (`setup.ts:49-51`);
    /// it does not veto the auto-enable arm, which never reads the override.
    pub chrome_flag: Option<bool>,
    /// `getSessionBypassPermissionsMode()` (`src/bootstrap/state.ts:1264-1266`),
    /// resolved once from the run's permission mode. The Chrome MCP entry
    /// carries `CLAUDE_CHROME_PERMISSION_MODE=skip_all_permission_checks` when
    /// true (`setup.ts:101-105`).
    pub session_bypass_permissions: bool,
    /// The settings paths `/voice`'s dictation-language hint counters resolve
    /// through — `voiceLangHintShownCount` / `voiceLangHintLastLanguage` are
    /// global-config keys (`src/utils/config.ts:358-359`), written by
    /// `src/commands/voice/voice.ts:126-146`.
    ///
    /// `None` keeps the ladder [`SlashState::settings`] spells. [`SlashState::at`]
    /// pins it inside its throwaway config home, because that constructor
    /// promises every path in the state lives under one temp directory and the
    /// hint write is the only global-config write a slash command performs.
    pub voice_language_paths: Option<crate::config::SettingsPaths>,
}

/// The credential facts a wave command asks about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlashCredentials {
    /// A bearer token usable against the claude.ai OAuth API.
    pub oauth_token: Option<String>,
    /// The account `subscriptionType`, when a stored account record has one.
    pub subscription_type: Option<String>,
    /// `oauthAccount.organizationRole`, which decides whether a team or
    /// enterprise member has billing access
    /// (`hasClaudeAiBillingAccess`, src/utils/billing.ts:53-78).
    pub organization_role: Option<String>,
    /// `oauthAccount.billingType`, which `isOverageProvisioningAllowed()`
    /// requires to be a purchasable plan before `/extra-usage` exists at all
    /// (src/utils/auth.ts:1627-1647).
    pub billing_type: Option<String>,
    /// `oauthAccount.organizationUuid`, the org UUID `prepareApiRequest`
    /// (`teleport.rs`) requires alongside the bearer. Resolved via the
    /// `remote_trigger::resolve_organization_uuid` seam; the profile-fetch
    /// fallback (`client.ts:446-455`) is not reachable from that seam.
    pub organization_uuid: Option<String>,
    /// `oauthAccount.accountUuid`, the key of the Grove config cache that
    /// `isQualifiedForGrove()` requires before `/privacy-settings` queries the
    /// API (src/services/api/grove.ts:162-168).
    pub account_uuid: Option<String>,
}

/// The billing types legacy lets purchase extra usage
/// (`isOverageProvisioningAllowed`, src/utils/auth.ts:1636-1644).
const EXTRA_USAGE_BILLING_TYPES: &[&str] = &[
    "stripe_subscription",
    "stripe_subscription_contracted",
    "apple_subscription",
    "google_play_subscription",
];

/// The org roles that count as billing administration
/// (`hasClaudeAiBillingAccess`, src/utils/billing.ts:74-77).
const BILLING_ADMIN_ROLES: &[&str] = &["admin", "billing", "owner", "primary_owner"];

/// The gates the wave commands branch on, read once by `SlashState::resolve`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlashGates {
    /// `DISABLE_EXTRA_USAGE_COMMAND` removes `/extra-usage`
    /// (src/commands/extra-usage/index.ts:6-11).
    pub extra_usage_disabled: bool,
    /// `CLAUDE_CODE_DISABLE_FAST_MODE` hides `/fast`
    /// (`isFastModeEnabled`, src/utils/fastMode.ts).
    pub fast_mode_disabled: bool,
    /// `CODENESS_ADVISOR_ALLOWED`, the documented local stand-in for the
    /// GrowthBook config `tengu_sage_compass` that gates `/advisor`
    /// (src/utils/advisor.ts:55-71).
    pub advisor_configurable: bool,
    /// `CODENESS_VOICE_ALLOWED`, the local stand-in for the `VOICE_MODE` build
    /// feature minus the `tengu_amber_quartz_disabled` kill switch
    /// (src/voice/voiceModeEnabled.ts:20-27).
    pub voice_allowed: bool,
    /// `process.env.USER_TYPE === 'ant'`, which unlocks the internal advisor
    /// predicates and the internal thinkback marketplace.
    pub internal_user: bool,
    /// `DISABLE_INSTALL_GITHUB_APP_COMMAND`
    /// (src/commands/install-github-app/index.ts:9).
    pub install_github_app_disabled: bool,
    /// `CLAUDE_CODE_BRIEF`, the environment branch of legacy
    /// `isBriefEntitled()` (`src/tools/BriefTool/BriefTool.ts:88-100`). The
    /// `KAIROS` build feature the same predicate requires is absent from this
    /// restored external build, so the environment flag is the local gate.
    pub brief_entitled: bool,
    /// `CLAUDE_CODE_REMOTE` / remote mode, which makes `/reload-plugins`
    /// re-pull downloaded user settings first (src/commands/reload-plugins/
    /// reload-plugins.ts:24-35).
    pub remote_mode: bool,
    /// The settings-sync download direction gate (`CODENESS_SETTINGS_SYNC_DOWNLOAD`),
    /// the local stand-in for the measured-false `DOWNLOAD_USER_SETTINGS`
    /// build literal plus GrowthBook's `tengu_strap_foyer`. Read once here so
    /// the reload handler does not consult the process environment behind a
    /// test's back.
    pub settings_sync_download: bool,
    /// Legacy `isEssentialTrafficOnly()` (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`,
    /// src/utils/privacyLevel.ts:20-36). Grove checks it before any request and
    /// reports failure when it is set (src/services/api/grove.ts:55-57), so the
    /// privacy-settings command degrades to its fallback text without touching
    /// the network.
    pub essential_traffic_only: bool,
    /// The legacy build feature `feature('ULTRAPLAN')`. `/ultraplan`'s own
    /// `isEnabled()` is the literal `"external" === 'ant'`
    /// (src/commands/ultraplan.tsx:466), which is false in this restored
    /// external build, and `src/commands.ts:108-110` only requires the module
    /// when `feature('ULTRAPLAN')` is set. Both legs are closed in legacy, so
    /// the default here is `false` — that is what legacy actually is, not a
    /// Rust gap. `CODENESS_ULTRAPLAN_ENABLED=1` is the documented local
    /// stand-in for an ant-style build.
    pub ultraplan_enabled: bool,
    /// `CODENESS_WEB_SETUP_ALLOWED`, the documented local stand-in for BOTH
    /// `/web-setup` gate legs: the GrowthBook flag `tengu_cobalt_lantern`
    /// (src/commands/remote-setup/index.ts:13-16) and the
    /// `allow_remote_sessions` org policy (`:15`, also the sole `isHidden`
    /// leg at `:17-19`, which the `policyLimits` subsystem would answer).
    /// The Rust CLI has no GrowthBook reader and no policy subsystem, so the
    /// two legs fold into this one presence-rule stand-in — the same
    /// reduction `advisor_configurable` and `voice_allowed` use for their
    /// unreadable legacy gates.
    pub web_setup_allowed: bool,
    /// `DISABLE_COMPACT` removes `/compact`
    /// (`src/commands/compact/index.ts:9`).
    pub compact_disabled: bool,
    /// `DISABLE_DOCTOR_COMMAND` removes `/doctor`
    /// (`src/commands/doctor/index.ts:7`).
    pub doctor_disabled: bool,
    /// `DISABLE_LOGIN_COMMAND` removes `/login`
    /// (`src/commands/login/index.ts:12`).
    pub login_disabled: bool,
    /// `DISABLE_LOGOUT_COMMAND` removes `/logout`
    /// (`src/commands/logout/index.ts:8`).
    pub logout_disabled: bool,
    /// `DISABLE_UPGRADE_COMMAND` removes `/upgrade`
    /// (`src/commands/upgrade/index.ts:10`).
    pub upgrade_disabled: bool,
    /// `DISABLE_FEEDBACK_COMMAND` / `DISABLE_BUG_COMMAND` remove `/feedback`
    /// and its `bug` alias (`src/commands/feedback/index.ts:12-23`).
    pub feedback_disabled: bool,
    /// The local stand-in for `isKeybindingCustomizationEnabled()`, which is a
    /// GrowthBook preview flag and therefore false in a fresh external build.
    /// `/keybindings` is hidden until this is opened.
    pub keybindings_disabled: bool,
    /// The local stand-in for `/passes`' cached referral eligibility. Legacy
    /// hides the command until the referral cache says the account is eligible;
    /// the Rust CLI has no referral service, so this stays closed by default.
    pub passes_available: bool,
    /// The four CodeNess-only slash commands (`/commands`, `/history`, `/install`,
    /// `/pwd`) are hidden unless this is opened. They have no legacy counterpart,
    /// so an external build that wants codeness's palette must not advertise them.
    pub rust_extensions_visible: bool,
    /// `tengu_thinkback` stand-in: `/think-back` is a GrowthBook-gated
    /// year-in-review surface and is hidden in a fresh external build.
    pub thinkback_enabled: bool,
    /// `tengu_review_bughunter_config.enabled` stand-in: `/ultrareview` is
    /// hidden unless the operator opens it.
    pub ultrareview_enabled: bool,
}

impl SlashGates {
    /// Read the gates from the environment the way legacy reads its flags.
    pub fn from_env() -> Self {
        Self::resolve(
            |name| std::env::var(name).ok(),
            // `var_os` for the presence-only gate: legacy asks whether the
            // variable exists, so a non-Unicode value still counts.
            |name| std::env::var_os(name).is_some_and(|value| !value.is_empty()),
        )
    }

    /// Build the gates from a variable lookup instead of the process
    /// environment. Production always calls [`Self::from_env`]; the seam exists
    /// because `CLAUDE_CODE_REMOTE` is read by `context` and `skills` too, so a
    /// test that wrote the shared process environment would race those readers.
    fn resolve(read: impl Fn(&str) -> Option<String>, present: impl Fn(&str) -> bool) -> Self {
        // The legacy `isEnvTruthy` ports: ONLY {1,true,yes,on}. The presence
        // helper would let `DISABLE_EXTRA_USAGE_COMMAND=2`,
        // `CLAUDE_CODE_DISABLE_FAST_MODE=2`, `CLAUDE_CODE_BRIEF=xyz` and
        // `CLAUDE_CODE_REMOTE=NOPE` open surfaces legacy keeps closed.
        let truthy =
            |name: &str| read(name).is_some_and(|value| crate::config::is_env_truthy(&value));
        // The `CODENESS_*` local stand-ins: presence rule, because legacy has no
        // counterpart to diverge from.
        let on = |name: &str| read(name).is_some_and(|value| env_present_and_on_value(&value));
        Self {
            // `DISABLE_EXTRA_USAGE_COMMAND` at src/commands/extra-usage/index.ts:7
            // and `CLAUDE_CODE_DISABLE_FAST_MODE` at src/utils/fastMode.ts:39
            // (also src/query/config.ts:43) are read through `isEnvTruthy`.
            extra_usage_disabled: truthy("DISABLE_EXTRA_USAGE_COMMAND"),
            fast_mode_disabled: truthy("CLAUDE_CODE_DISABLE_FAST_MODE"),
            // No legacy counterpart for these two: `grep -r CODENESS_ src/` is
            // empty, so they are stand-ins this fork invented. Legacy reaches
            // the same state with no environment variable at all — a GrowthBook
            // config (`tengu_sage_compass`, src/utils/advisor.ts:53-58, 71-73)
            // and a build feature (`feature('VOICE_MODE')`,
            // src/voice/voiceModeEnabled.ts:20-22). Since legacy defines no
            // truthiness rule for them, there is nothing to diverge from: the
            // presence helper is the operator-facing contract (set it to
            // anything but an explicit negative to open the surface).
            advisor_configurable: on("CODENESS_ADVISOR_ALLOWED"),
            voice_allowed: on("CODENESS_VOICE_ALLOWED"),
            internal_user: read("USER_TYPE").is_some_and(|value| value == "ant"),
            // These three mirror legacy `isEnvTruthy`, which accepts ONLY
            // {1,true,yes,on}: `DISABLE_INSTALL_GITHUB_APP_COMMAND`
            // (src/commands/install-github-app/index.ts:9), `CLAUDE_CODE_BRIEF`
            // (src/tools/BriefTool/BriefTool.ts:93) and `CLAUDE_CODE_REMOTE`
            // (src/commands/reload-plugins/reload-plugins.ts:26).
            // `env_present_and_on` is the *presence* helper for terminal/IDE
            // detection, where a Cursor GUID must count as set; using it here
            // let `CLAUDE_CODE_REMOTE=2` mean remote in Rust and not in legacy.
            // Proven by .tmp-vim-probe/envflag-vs-isEnvTruthy-oracle.ts and
            // pinned by `remote_brief_and_github_gates_follow_legacy_truthiness`
            // below. Field polarity is unchanged: legacy gates
            // /install-github-app's *visibility* with `!isEnvTruthy`, so
            // "disabled" == truthy.
            install_github_app_disabled: truthy("DISABLE_INSTALL_GITHUB_APP_COMMAND"),
            brief_entitled: truthy("CLAUDE_CODE_BRIEF"),
            remote_mode: truthy("CLAUDE_CODE_REMOTE"),
            settings_sync_download: truthy(crate::settings_sync::DOWNLOAD_GATE_ENV),
            // Legacy tests this variable for non-emptiness, not truthiness
            // (privacyLevel.ts:21), so "0" and "false" still restrict traffic.
            essential_traffic_only: present("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"),
            // Off by default: legacy's `/ultraplan` `isEnabled()` is the literal
            // `"external" === 'ant'` (src/commands/ultraplan.tsx:466), false in
            // this restored external build. Only the documented local stand-in
            // opens it.
            // No legacy counterpart: `grep -r CODENESS_ src/` is empty, so
            // this is the local stand-in for the two legs legacy reads
            // remotely (index.ts:13-19).
            web_setup_allowed: on("CODENESS_WEB_SETUP_ALLOWED"),
            ultraplan_enabled: on("CODENESS_ULTRAPLAN_ENABLED"),
            compact_disabled: truthy("DISABLE_COMPACT"),
            doctor_disabled: truthy("DISABLE_DOCTOR_COMMAND"),
            login_disabled: truthy("DISABLE_LOGIN_COMMAND"),
            logout_disabled: truthy("DISABLE_LOGOUT_COMMAND"),
            upgrade_disabled: truthy("DISABLE_UPGRADE_COMMAND"),
            feedback_disabled: truthy("DISABLE_FEEDBACK_COMMAND") || truthy("DISABLE_BUG_COMMAND"),
            // `isKeybindingCustomizationEnabled()` reads GrowthBook's
            // `tengu_keybinding_customization_release`, default false. The
            // Rust stand-in is the same `CODENESS_KEYBINDING_CUSTOMIZATION`
            // presence rule [`keybinding_customization_enabled`] uses.
            keybindings_disabled: !on("CODENESS_KEYBINDING_CUSTOMIZATION"),
            // Legacy gates `/passes` on a cached referral-eligibility answer.
            // No referral client exists here, so the surface is closed unless
            // the operator explicitly opens it.
            passes_available: on("CODENESS_PASSES_AVAILABLE"),
            rust_extensions_visible: on("CODENESS_SHOW_EXTENSIONS"),
            thinkback_enabled: on("CODENESS_THINKBACK_ALLOWED"),
            ultrareview_enabled: on("CODENESS_ULTRAREVIEW_ALLOWED"),
        }
    }
}

impl SlashState {
    /// Resolve the real state for a project directory, active session and
    /// front-end model override.
    pub fn resolve(
        project: &std::path::Path,
        session_id: Option<&str>,
        model_override: Option<&str>,
    ) -> Result<Self> {
        let paths = crate::bootstrap::LifecyclePaths::resolve()?;
        // Legacy `getDesktopPath()` (`src/utils/file.ts:480-537`): the desktop
        // when it exists, otherwise the home directory — never a `data`
        // subdirectory. Measured on the Windows probe: with `HOME` pointing at
        // a fresh temp dir (no `Desktop` child) legacy wrote both heap files
        // directly under that home. `dirs::desktop_dir()` returns the path even
        // when the directory is absent, so existence is the discriminator.
        // `CODENESS_HEAPDUMP_DIR` remains the documented local override.
        let dump_dir = std::env::var_os("CODENESS_HEAPDUMP_DIR")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                // Legacy checks `homedir()/Desktop` (it does not consult the
                // Windows known-folder API), so `USERPROFILE` must win here.
                crate::config::home_dir()
                    .map(|home| home.join("Desktop"))
                    .filter(|dir| dir.is_dir())
            })
            .or_else(crate::config::home_dir)
            .unwrap_or_else(|| paths.data_dir.clone());
        let install_dir = std::env::var_os("CODENESS_INSTALL_DIR")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from);
        let state = Self {
            project: project.to_path_buf(),
            config_home: paths.config_dir,
            data_dir: paths.data_dir,
            session_id: session_id.map(str::to_owned),
            model_override: model_override.map(str::to_owned),
            credentials: None,
            gates: SlashGates::from_env(),
            dump_dir,
            install_dir,
            teammate: crate::tools::TeamIdentity::from_env().is_teammate(),
            non_interactive: false,
            chrome_flag: slash_runtime().chrome_flag,
            session_bypass_permissions: slash_runtime().session_bypass_permissions,
            voice_language_paths: None,
        };
        Ok(state.with_resolved_credentials())
    }

    /// State pointed at explicit directories, with every gate closed and no
    /// credentials. Used by tests and by callers that manage their own
    /// configuration home.
    pub fn at(project: &std::path::Path, config_home: &std::path::Path) -> Self {
        let data_dir = config_home.join("data");
        Self {
            project: project.to_path_buf(),
            config_home: config_home.to_path_buf(),
            dump_dir: data_dir.join("dumps"),
            data_dir,
            session_id: None,
            model_override: None,
            credentials: None,
            gates: SlashGates::default(),
            install_dir: None,
            teammate: false,
            non_interactive: false,
            chrome_flag: None,
            session_bypass_permissions: false,
            voice_language_paths: Some(voice_language_paths_for(config_home, project)),
        }
    }

    /// Re-point an already-resolved state at another configuration home,
    /// keeping its session, model, gates and teammate flag but re-reading the
    /// account record from the new home. This is what lets a dispatch-level
    /// test exercise a writing command safely: neither the real `~/.codeness`
    /// nor its credentials are ever used.
    pub fn with_config_home(self, config_home: &std::path::Path) -> Self {
        let data_dir = config_home.join("data");
        // A pinned voice settings view follows the state to its new home; the
        // production ladder stays `None` and keeps resolving through
        // `settings()`.
        let voice_language_paths = self
            .voice_language_paths
            .as_ref()
            .map(|_| voice_language_paths_for(config_home, &self.project));
        let state = Self {
            config_home: config_home.to_path_buf(),
            data_dir: data_dir.clone(),
            dump_dir: data_dir.join("dumps"),
            voice_language_paths,
            ..self
        };
        state.with_resolved_credentials()
    }

    /// Resolve the credential facts from the persisted Rust account record.
    pub fn with_resolved_credentials(mut self) -> Self {
        let oauth_record = self.oauth_account_record();
        let global_config = self.read_config().ok();
        self.credentials = Some(SlashCredentials {
            oauth_token: Self::environment_bearer().or_else(|| {
                crate::tools::remote_trigger::resolve_access_token(
                    oauth_record.as_ref(),
                    oauth_record.as_ref(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0),
                )
                .or_else(|| self.stored_oauth_token())
            }),
            subscription_type: self.stored_account_field("subscriptionType"),
            organization_role: self.stored_account_field("organizationRole"),
            billing_type: self.stored_account_field("billingType"),
            organization_uuid: crate::tools::remote_trigger::resolve_organization_uuid(
                global_config.as_ref().and_then(|c| c.get("oauthAccount")),
                oauth_record.as_ref(),
            ),
            account_uuid: self.stored_account_field("accountUuid"),
        });
        self
    }

    /// Read the OAuth bearer from the same places legacy does: the environment
    /// token, then the persisted Rust credential record.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_credentials(mut self, credentials: SlashCredentials) -> Self {
        self.credentials = Some(credentials);
        self
    }

    fn environment_bearer() -> Option<String> {
        ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.trim().is_empty())
    }

    fn oauth_account_record(&self) -> Option<serde_json::Value> {
        optional_oauth_credential_record(&self.config_home)
            .ok()
            .flatten()
    }

    fn stored_oauth_token(&self) -> Option<String> {
        let record = self.oauth_account_record()?;
        record
            .get("accessToken")
            .or_else(|| record.get("access_token"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .filter(|token| !token.trim().is_empty())
    }

    /// Read one field of the persisted account record, accepting either the
    /// camelCase legacy spelling or a snake_case one.
    fn stored_account_field(&self, key: &str) -> Option<String> {
        let value = self.oauth_account_record()?;
        let account = value.get("account").unwrap_or(&value);
        let snake = {
            let mut text = String::new();
            for character in key.chars() {
                if character.is_ascii_uppercase() && !text.is_empty() {
                    text.push('_');
                }
                text.push(character.to_ascii_lowercase());
            }
            text
        };
        account
            .get(key)
            .or_else(|| account.get(snake.as_str()))
            .and_then(|value| match value {
                serde_json::Value::String(text) => Some(text.clone()),
                serde_json::Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
    }

    fn stored_subscription_type(&self) -> Option<String> {
        self.stored_account_field("subscriptionType")
    }

    fn config_file(&self) -> std::path::PathBuf {
        self.config_home.join("config.json")
    }

    fn read_config(&self) -> Result<serde_json::Map<String, serde_json::Value>> {
        read_json_object_or_default(&self.config_file())
    }

    fn write_config(&self, config: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        write_json_object(&self.config_file(), config)
    }

    fn config_string(&self, key: &str) -> Option<String> {
        self.read_config()
            .ok()?
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    /// The writable user settings chain for this state.
    fn settings(&self) -> crate::config::SettingsPaths {
        crate::config::SettingsPaths::from_parts(
            &self.config_home,
            legacy_config_dir(),
            &self.project,
            crate::config::managed_settings_dir(),
        )
    }

    /// The settings view `/voice`'s hint counters use: the pinned one when this
    /// state was built with an explicit home, the ladder otherwise.
    fn voice_language_settings(&self) -> crate::config::SettingsPaths {
        self.voice_language_paths
            .clone()
            .unwrap_or_else(|| self.settings())
    }

    /// Legacy `getInitialSettings()` reduced to the user source, which is the
    /// source every command in this wave writes.
    fn user_setting(&self, key: &str) -> Option<serde_json::Value> {
        self.settings().read_user_setting(key)
    }

    /// Legacy `updateSettingsForSource('userSettings', update)`.
    fn update_user_settings(&self, update: &serde_json::Value) -> Result<()> {
        crate::config::update_settings_for_source(
            &self.settings(),
            crate::config::SettingSource::User,
            update,
        )
    }

    fn bump_config_counter(&self, key: &str) -> Result<u64> {
        let mut config = self.read_config()?;
        let next = config
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            + 1;
        config.insert(key.to_owned(), serde_json::Value::from(next));
        self.write_config(&config)?;
        Ok(next)
    }

    /// True when a claude.ai OAuth bearer is available, the condition legacy
    /// `isClaudeAISubscriber()` narrows to for this CLI.
    fn first_party_oauth(&self) -> bool {
        self.bearer().is_some()
    }

    /// Legacy `meetsAvailabilityRequirement` (`src/commands.ts:429-448`):
    /// each `availability` entry is one requirement, any match admits. The
    /// `claude-ai` arm is `isClaudeAISubscriber()`, the `console` arm is
    /// `console_api_customer()`. Commands that declare no `availability`
    /// skip this check entirely (callers must not gate on it).
    fn meets_availability(&self, availability: &[&str]) -> bool {
        availability.iter().any(|requirement| match *requirement {
            "claude-ai" => self.first_party_oauth(),
            "console" => self.console_api_customer(),
            _ => false,
        })
    }

    /// Legacy `console` arm (`src/commands.ts:433-443`): a direct 1P API
    /// customer — not a subscriber, not on Bedrock/Vertex/Foundry
    /// (`isUsing3PServices`, `src/utils/auth.ts:1736-1742`), and on a
    /// first-party base URL (`isFirstPartyAnthropicBaseUrl`,
    /// `src/utils/model/providers.ts:25-40`, which is `true` when
    /// `ANTHROPIC_BASE_URL` is unset or points at `api.anthropic.com` —
    /// plus `api-staging.anthropic.com` for the `ant` build).
    fn console_api_customer(&self) -> bool {
        if self.first_party_oauth() {
            return false;
        }
        let third_party = [
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ]
        .iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| crate::config::is_env_truthy(&value))
        });
        if third_party {
            return false;
        }
        let base_url = std::env::var("ANTHROPIC_BASE_URL").ok();
        let Some(base_url) = base_url.filter(|value| !value.is_empty()) else {
            return true;
        };
        // The host check is legacy's `allowedHosts.includes(host)` against
        // the parsed `URL.host` (providers.ts:30-39); `reqwest::Url` reports
        // the same host (lower-cased, port stripped) and an unparseable
        // value fails the check the same way `new URL(...)` throws into the
        // catch arm.
        let Ok(parsed) = reqwest::Url::parse(&base_url) else {
            return false;
        };
        let host = parsed.host_str().unwrap_or("");
        match host {
            "api.anthropic.com" => true,
            "api-staging.anthropic.com" => {
                std::env::var("USER_TYPE").is_ok_and(|value| value == "ant")
            }
            _ => false,
        }
    }

    fn bearer(&self) -> Option<String> {
        self.credentials
            .as_ref()
            .and_then(|value| value.oauth_token.clone())
    }

    fn auth_method(&self) -> String {
        crate::auth::inspect()
            .map(|status| status.auth_method)
            .unwrap_or_else(|_| "unknown".to_owned())
    }

    /// Legacy `appState.advisorModel`, persisted with
    /// `updateSettingsForSource('userSettings', …)`.
    fn advisor_model(&self) -> Option<String> {
        self.user_setting("advisorModel")
            .and_then(|value| value.as_str().map(str::to_owned))
    }

    fn set_advisor_model(&self, model: &str) -> Result<()> {
        self.update_user_settings(&serde_json::json!({ "advisorModel": model }))
    }

    fn unset_advisor_model(&self) -> Result<()> {
        self.update_user_settings(&serde_json::json!({ "advisorModel": null }))
    }

    /// Legacy `getSettings().availableModels`.
    fn available_models(&self) -> Vec<String> {
        self.user_setting("availableModels")
            .and_then(|value| value.as_array().cloned())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn tier_map(&self) -> serde_json::Map<String, serde_json::Value> {
        self.user_setting("modelSelection")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    fn tier_value(&self, tier: &str) -> Option<String> {
        self.tier_map().get(tier).and_then(|value| {
            value.as_str().map(str::to_owned).or_else(|| {
                value
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        })
    }

    fn model_settings_document(&self) -> serde_json::Value {
        serde_json::json!({
            "modelAliases": self.user_setting("modelAliases").unwrap_or(serde_json::Value::Null),
            "modelSelection": self.user_setting("modelSelection").unwrap_or(serde_json::Value::Null)
        })
    }
}

/// Legacy `src/tools/AgentTool/agentColorManager.ts:10-19`.
pub const AGENT_COLORS: &[&str] = &[
    "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
];

/// Legacy `src/commands/color/color.ts:18`.
const AGENT_COLOR_RESET_ALIASES: &[&str] = &["default", "reset", "none", "gray", "grey"];

/// One available agent color, in legacy picker order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn agent_colors() -> &'static [&'static str] {
    AGENT_COLORS
}

/// The transcript `/color` appends to: legacy `getTranscriptPath()` builds
/// `<data>/projects/<sanitized-cwd>/<sessionId>.jsonl` and `saveAgentColor`
/// appends an `agent-color` entry to it
/// (src/utils/sessionStorage.ts:838-851).
fn session_color_transcript(state: &SlashState) -> Result<(std::path::PathBuf, String)> {
    let session_id = state.session_id.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "/color needs an active session to record the color against; run a prompt first"
        )
    })?;
    let transcript = crate::session::legacy_project_dir(&state.data_dir, &state.project)
        .join(format!("{session_id}.jsonl"));
    Ok((transcript, session_id))
}

/// Id for one transcript entry. Legacy uses a UUID; the Rust binary has no uuid
/// dependency, so the id comes from the same monotonic sources the session id
/// uses and stays unique within and across processes.
fn transcript_entry_uuid() -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{:x}-{:x}-{:x}",
        elapsed.as_nanos(),
        std::process::id(),
        count
    )
}

/// `/color <color|default>` — legacy `src/commands/color/color.ts`.
///
/// Class A: validates against the legacy color list, appends the real
/// `agent-color` transcript entry that legacy persists, and returns the legacy
/// message. A swarm teammate is refused with the legacy text because teammate
/// colors belong to the leader.
pub fn color_text(state: &SlashState, argument: &str) -> Result<String> {
    if state.teammate {
        return Ok(
            "Cannot set color: This session is a swarm teammate. Teammate colors are assigned by the team leader."
                .to_owned(),
        );
    }
    if argument.trim().is_empty() {
        return Ok(format!(
            "Please provide a color. Available colors: {}, default",
            AGENT_COLORS.join(", ")
        ));
    }
    let requested = argument.trim().to_ascii_lowercase();
    let persisted = if AGENT_COLOR_RESET_ALIASES.contains(&requested.as_str()) {
        "default".to_owned()
    } else if AGENT_COLORS.contains(&requested.as_str()) {
        requested.clone()
    } else {
        return Ok(format!(
            "Invalid color \"{requested}\". Available colors: {}, default",
            AGENT_COLORS.join(", ")
        ));
    };
    let (transcript, session_id) = session_color_transcript(state)?;
    let entry = crate::session_jsonl::TranscriptWrite::new(
        crate::session_jsonl::EntryKind::AgentColor,
        transcript_entry_uuid(),
        timestamp_now(),
    )
    .field("agentColor", serde_json::Value::String(persisted.clone()))
    .field("sessionId", serde_json::Value::String(session_id));
    crate::session_jsonl::append_entry(&state.data_dir, &transcript, &entry).with_context(
        || {
            format!(
                "could not record the session color in {}",
                transcript.display()
            )
        },
    )?;
    let mut message = if persisted == "default" {
        "Session color reset to default".to_owned()
    } else {
        format!("Session color set to: {requested}")
    };
    if !self_agent_color_renders(&requested) {
        message.push_str(
            "\nThe Rust TUI does not paint a session color yet, so it takes effect on a front end that does.",
        );
    }
    Ok(message)
}

/// Whether the Rust terminal front end paints `standaloneAgentContext.color`.
/// Until it does, `/color` must not claim the prompt bar changed.
fn self_agent_color_renders(_color: &str) -> bool {
    false
}

/// `/install-slack-app` — legacy `src/commands/install-slack-app/install-slack-app.ts`.
///
/// Legacy `call()` takes zero arguments: there is no option to parse, the
/// click counter moves and the Slack marketplace page is handed to the browser
/// unconditionally. The success and fallback texts are verbatim.
/// `supportsNonInteractive: false` (`index.ts:8`) keeps a piped run from
/// opening a window; legacy never dispatches the command headless, so the
/// refusal wording is ours.
pub fn install_slack_app_text(state: &SlashState) -> Result<String> {
    const SLACK_APP_URL: &str = "https://slack.com/marketplace/A08SF47R6P4-claude";
    if state.non_interactive {
        bail!(
            "/install-slack-app is unavailable in a non-interactive session; it opens a browser window"
        );
    }
    // `availability: ['claude-ai']`
    // (`src/commands/install-slack-app/index.ts:7`) — a non-subscriber never
    // sees the command (see `meets_availability`), and the click counter
    // must not move for a command legacy filters out before dispatch.
    if !state.meets_availability(&["claude-ai"]) {
        bail!(
            "/install-slack-app is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/install-slack-app/index.ts:7 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    state.bump_config_counter("slackAppInstallCount")?;
    match open_browser(SLACK_APP_URL) {
        Ok(()) => Ok("Opening Slack app installation page in browser…".to_owned()),
        Err(_) => Ok(format!("Couldn't open browser. Visit: {SLACK_APP_URL}")),
    }
}

/// `/desktop` (alias `app`) — legacy `src/commands/desktop/`.
///
/// `index.ts:3-24`: description verbatim, alias `app`, `availability:
/// ['claude-ai']`, and a platform gate that keeps the command alive on macOS
/// and win32 x64 only. The handoff strings are
/// `src/components/DesktopHandoff.tsx`; the deep link and its per-platform
/// opener are `src/utils/desktopDeepLink.ts`. Two legacy steps have no Rust
/// equivalent and are named rather than faked: the y/n keystroke that starts
/// the download, and the `gracefulShutdown` that exits the CLI after the
/// handoff (`DesktopHandoff.tsx:186-191`).
const DESKTOP_DOCS_URL: &str = "https://clau.de/desktop";

/// `MIN_DESKTOP_VERSION` (`desktopDeepLink.ts:11`) and the version check
/// `getDesktopInstallStatus` performs against it.
const DESKTOP_MIN_VERSION: (u64, u64, u64) = (1, 1, 2396);

fn desktop_supported(arch_is_x64: bool) -> bool {
    arch_is_x64
}

/// `getDownloadUrl()` (`DesktopHandoff.tsx:13-20`): win32 gets the x64 exe.
/// This Windows-only port never reaches the component's darwin-default arm.
fn desktop_download_url() -> &'static str {
    "https://claude.ai/api/desktop/win32/x64/exe/latest/redirect"
}

/// `semverCoerce`-lite: the leading numeric run of each of the first three
/// dot-separated segments. `None` when no digit is present at all, matching
/// the `semverCoerce(v) !== null` filter in `getDesktopVersion`
/// (`desktopDeepLink.ts:114`).
fn desktop_version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = [0u64; 3];
    let mut seen = false;
    for (index, segment) in version.split('.').take(3).enumerate() {
        let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            seen = true;
            parts[index] = digits.parse().unwrap_or(0);
        }
    }
    seen.then_some((parts[0], parts[1], parts[2]))
}

/// The highest `app-X.Y.Z` version in a Squirrel install directory
/// (`getDesktopVersion`, `desktopDeepLink.ts:103-124`).
fn windows_desktop_version(install_dir: &std::path::Path) -> Option<String> {
    let entries = std::fs::read_dir(install_dir).ok()?;
    let mut best: Option<((u64, u64, u64), String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix("app-") else {
            continue;
        };
        let Some(parsed) = desktop_version_tuple(version) else {
            continue;
        };
        if best.as_ref().is_none_or(|(current, _)| parsed > *current) {
            best = Some((parsed, version.to_owned()));
        }
    }
    best.map(|(_, version)| version)
}

/// The three states `getDesktopInstallStatus` reports
/// (`desktopDeepLink.ts:129-162`). The ready state carries no version: legacy
/// reads the detected version only for the too-old message
/// (`DesktopHandoff.tsx:79-83`).
enum DesktopInstallStatus {
    NotInstalled,
    VersionTooOld { version: String },
    Ready,
}

/// The pure core of `getDesktopInstallStatus`: an undetectable version is
/// `ready` with `unknown` (`desktopDeepLink.ts:151-154`), but a version that
/// cannot be coerced is `version-too-old` (`:156-159`).
fn desktop_install_status_from(installed: bool, version: Option<String>) -> DesktopInstallStatus {
    if !installed {
        return DesktopInstallStatus::NotInstalled;
    }
    let Some(version) = version else {
        return DesktopInstallStatus::Ready;
    };
    match desktop_version_tuple(&version) {
        Some(found) if found >= DESKTOP_MIN_VERSION => DesktopInstallStatus::Ready,
        _ => DesktopInstallStatus::VersionTooOld { version },
    }
}

/// `isDesktopInstalled`'s Windows union: legacy queries the `claude://`
/// handler (`desktopDeepLink.ts:70-78`), while the version still comes from
/// the Squirrel directory. Either signal counts as installed, so a stale
/// directory cannot report Ready without a protocol handler that could act on
/// the deep link, and an install registered elsewhere is not called missing.
fn desktop_installed(install_dir: Option<&std::path::Path>, protocol_registered: bool) -> bool {
    protocol_registered || install_dir.is_some_and(|directory| directory.is_dir())
}

/// `reg query HKEY_CLASSES_ROOT\claude /ve` (`desktopDeepLink.ts:69-78`).
/// Tests never spawn it: [`desktop_install_status`] is not called by the unit
/// suite, and the pure OR above is what the tests pin.
fn windows_desktop_protocol_registered() -> bool {
    std::process::Command::new("reg")
        .args(["query", "HKEY_CLASSES_ROOT\\claude", "/ve"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// The platform probes behind `isDesktopInstalled` / `getDesktopVersion`.
fn desktop_install_status() -> DesktopInstallStatus {
    let install_dir = std::env::var_os("LOCALAPPDATA")
        .map(|base| std::path::PathBuf::from(base).join("AnthropicClaude"));
    if !desktop_installed(
        install_dir.as_deref(),
        windows_desktop_protocol_registered(),
    ) {
        return DesktopInstallStatus::NotInstalled;
    }
    let version = install_dir
        .as_deref()
        .filter(|directory| directory.is_dir())
        .and_then(windows_desktop_version);
    desktop_install_status_from(true, version)
}

/// The WHATWG `application/x-www-form-urlencoded` serializer `URLSearchParams`
/// uses in `buildDesktopDeepLink` (`desktopDeepLink.ts:35-41`): `*`, `-`, `.`
/// and `_` are left bare, and a space serializes as `+`.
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

/// `claude://resume?session={id}&cwd={cwd}` (`desktopDeepLink.ts:35-41`). The
/// dev-mode `claude-dev` protocol is an Electron-dev-only branch, and the Rust
/// CLI is not that app, so the released protocol is always used.
fn desktop_deep_link(session_id: &str, cwd: &str) -> String {
    format!(
        "claude://resume?session={}&cwd={}",
        search_param_encode(session_id),
        search_param_encode(cwd)
    )
}

// ---------------------------------------------------------------------------
// githubRepoPathMapping.ts — GitHub repo slug ↔ known local clone
// ---------------------------------------------------------------------------

/// `getKnownPathsForRepo` (`githubRepoPathMapping.ts:83-87`): the MRU list for
/// one repo slug. The key is lowercased by the config store, so matching is
/// case-insensitive while the stored paths keep their spelling.
pub fn known_paths_for_repo(config: &serde_json::Value, repo: &str) -> Vec<String> {
    crate::config::github_repo_paths_in(config, repo)
}

/// `filterExistingPaths` (`githubRepoPathMapping.ts:94-97`): keep only paths
/// that exist on disk, preserving MRU order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn filter_existing_paths(paths: impl IntoIterator<Item = String>) -> Vec<String> {
    paths
        .into_iter()
        .filter(|path| std::path::Path::new(path).exists())
        .collect()
}

/// `getRemoteUrlForDir` (`src/utils/git/gitFilesystem.ts:645-660`): read
/// `remote.origin.url` from the checkout's git config. Running `git config` in
/// the git root resolves the worktree/common-dir split the same way legacy's
/// `.git/config` walk does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn remote_origin_url<R: crate::teleport::GitRunner + ?Sized>(
    runner: &R,
    path: &std::path::Path,
) -> Option<String> {
    let root = crate::teleport::find_git_root(path)?;
    let output = runner.run(&["config", "--get", "remote.origin.url"], &root);
    if output.code != 0 {
        return None;
    }
    let url = output.stdout.trim().to_owned();
    (!url.is_empty()).then_some(url)
}

/// `validateRepoAtPath` (`githubRepoPathMapping.ts:105-125`): true when the
/// checkout's GitHub origin names `expected_repo`, compared case-insensitively.
/// A missing remote, a non-GitHub host (GHE) and an unparseable URL are all
/// `false`, exactly like legacy's two early returns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_repo_at_path(path: &std::path::Path, expected_repo: &str) -> bool {
    let Some(remote_url) = remote_origin_url(&crate::teleport::RealGitRunner, path) else {
        return false;
    };
    crate::teleport::parse_github_repository(&remote_url)
        .is_some_and(|actual| actual.eq_ignore_ascii_case(expected_repo))
}

/// `removePathFromRepo` (`githubRepoPathMapping.ts:133-165`): drop one path
/// from the persisted MRU, deleting the repo key when the list empties.
/// Returns whether the document changed; a path that was not tracked is a
/// no-op, and a config write only happens in the changing case.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_repo_path_from_mapping(
    paths: &crate::config::SettingsPaths,
    repo: &str,
    path_to_remove: &str,
) -> Result<bool> {
    let file = paths.legacy_global_config_file();
    let defaults = crate::config::default_global_config();
    let backup_dir = paths.codeness_home.join("backups");
    crate::config::update_global_config(&file, &defaults, Some(&backup_dir), |config| {
        Ok(crate::config::remove_github_repo_path_in(
            config,
            repo,
            path_to_remove,
        ))
    })
}

/// The cwd a deep link resolves to, mirroring `resolveCwd`
/// (`protocolHandler.ts:134-160`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeepLinkCwd {
    /// An explicit `?cwd=` parameter wins outright.
    Explicit(String),
    /// The repo link matched a local clone; `repo` is echoed so the launched
    /// instance can show which clone was selected.
    Repo { cwd: String, repo: String },
    /// No clone is known, so the link opens in the home directory instead of
    /// failing.
    Home(String),
}

impl DeepLinkCwd {
    pub fn cwd(&self) -> &str {
        match self {
            Self::Explicit(cwd) | Self::Repo { cwd, .. } | Self::Home(cwd) => cwd,
        }
    }

    pub fn resolved_repo(&self) -> Option<&str> {
        match self {
            Self::Repo { repo, .. } => Some(repo),
            _ => None,
        }
    }
}

/// `resolveCwd` (`protocolHandler.ts:134-160`): explicit cwd > MRU clone >
/// home. A repo that is not cloned locally is not an error — falling through
/// to home is what keeps a web link to an uncloned repo from dead-ending.
pub fn resolve_deep_link_cwd(
    explicit_cwd: Option<&str>,
    repo: Option<&str>,
    known_paths: impl FnOnce(&str) -> Vec<String>,
    path_exists: impl Fn(&str) -> bool,
    home: &str,
) -> DeepLinkCwd {
    if let Some(cwd) = explicit_cwd.filter(|cwd| !cwd.is_empty()) {
        return DeepLinkCwd::Explicit(cwd.to_owned());
    }
    if let Some(repo) = repo.filter(|repo| !repo.is_empty())
        && let Some(cwd) = known_paths(repo).into_iter().find(|path| path_exists(path))
    {
        return DeepLinkCwd::Repo {
            cwd,
            repo: repo.to_owned(),
        };
    }
    DeepLinkCwd::Home(home.to_owned())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SlashState {
    /// `getKnownPathsForRepo` over the global config this state's settings
    /// resolve to. A missing or corrupt config reads as the defaults, which
    /// means "no known clones".
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn known_paths_for_repo(&self, repo: &str) -> Vec<String> {
        let paths = self.settings();
        let file = paths.legacy_global_config_file();
        let defaults = crate::config::default_global_config();
        let backup_dir = paths.codeness_home.join("backups");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let config =
            crate::config::load_global_config(&file, &defaults, &backup_dir, now_ms).config;
        known_paths_for_repo(&config, repo)
    }

    /// `resolveCwd` for a deep link, reading the MRU store from this state.
    /// The Windows home directory is the legacy `homedir()` fallback.
    pub fn resolve_deep_link_cwd(&self, cwd: Option<&str>, repo: Option<&str>) -> DeepLinkCwd {
        let home = dirs::home_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.project.to_string_lossy().into_owned());
        resolve_deep_link_cwd(
            cwd,
            repo,
            |repo| self.known_paths_for_repo(repo),
            |path| std::path::Path::new(path).exists(),
            &home,
        )
    }
}



































































































































































 

/// The Windows opener `openDeepLink` uses (`desktopDeepLink.ts:168-200`).
/// The command is spawned through the same no-spawn seam as `open_browser`, so
/// a test asserts the shape without launching anything.
fn desktop_open_command(url: &str) -> (String, Vec<String>) {
    (
        "cmd".to_owned(),
        vec![
            "/c".to_owned(),
            "start".to_owned(),
            String::new(),
            url.to_owned(),
        ],
    )
}

fn desktop_handoff_text(state: &SlashState, status: DesktopInstallStatus) -> Result<String> {
    let download_prompt = |message: &str| {
        Ok(format!(
            "{message}\nDownload now? (y/n)\nThe Rust CLI cannot capture the y/n keystroke; download from {}\nLearn more at {DESKTOP_DOCS_URL}",
            desktop_download_url()
        ))
    };
    match status {
        DesktopInstallStatus::NotInstalled => download_prompt("Claude Desktop is not installed."),
        DesktopInstallStatus::VersionTooOld { version } => download_prompt(&format!(
            "Claude Desktop needs to be updated (found v{version}, need v1.1.2396+)."
        )),
        DesktopInstallStatus::Ready => {
            let Some(session_id) = state.session_id.as_deref() else {
                bail!(
                    "/desktop needs a session id for the resume deep link, and this session has none"
                )
            };
            let deep_link = desktop_deep_link(session_id, &state.project.display().to_string());
            let (program, args) = desktop_open_command(&deep_link);
            match spawn_browser(&program, &args) {
                Ok(()) => Ok("Session transferred to Claude Desktop".to_owned()),
                Err(_) => Ok(
                    "Error: Failed to open Claude Desktop. Please try opening it manually."
                        .to_owned(),
                ),
            }
        }
    }
}

/// `/desktop`'s `y` arm (`DesktopHandoff.tsx:49-54`): open the Windows
/// download redirect in the browser, ignore the launch result, and report the
/// same two lines either way.
pub fn desktop_download_text() -> String {
    let _ = open_browser(desktop_download_url());
    desktop_download_message()
}

/// The two lines `DesktopHandoff.tsx:49-54` reports whether or not the browser
/// launched.
pub fn desktop_download_message() -> String {
    "Starting download. Re-run /desktop once you\u{2019}ve installed the app.\nLearn more at https://clau.de/desktop"
        .to_owned()
}

pub fn desktop_text(state: &SlashState) -> Result<String> {
    // Local-jsx without `supportsNonInteractive`: legacy drops the command from
    // a headless run, so the piped refusal wording is ours.
    if state.non_interactive {
        bail!(
            "/desktop is unavailable in a non-interactive session; it hands the session to the desktop app"
        )
    }
    // `availability: ['claude-ai']` (`src/commands/desktop/index.ts:18`) —
    // the subscriber leg of the same `meetsAvailabilityRequirement` filter;
    // legacy requires it *and* the platform leg below on every host.
    if !state.meets_availability(&["claude-ai"]) {
        bail!(
            "/desktop is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/desktop/index.ts:18 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    if !desktop_supported(cfg!(target_arch = "x86_64")) {
        bail!(
            "/desktop is unavailable on this platform: legacy enables it on macOS and win32 x64 only (src/commands/desktop/index.ts:3-11)"
        );
    }
    let status = desktop_install_status();
    desktop_handoff_text(state, status)
}

/// The interactive half of `/desktop`: `Some(message)` when the handoff dialog
/// must ask y/n, `None` when the app is ready (the text path opens it).
pub fn desktop_download_prompt(session_id: Option<&str>) -> Option<String> {
    let state = crate::slash::wave_state(session_id).ok()?;
    if state.non_interactive
        || !state.meets_availability(&["claude-ai"])
        || !desktop_supported(cfg!(target_arch = "x86_64"))
    {
        return None;
    }
    match desktop_install_status() {
        DesktopInstallStatus::NotInstalled => Some("Claude Desktop is not installed.".to_owned()),
        DesktopInstallStatus::VersionTooOld { version } => Some(format!(
            "Claude Desktop needs to be updated (found v{version}, need v1.1.2396+)."
        )),
        DesktopInstallStatus::Ready => None,
    }
}

/// `/passes` — legacy `src/commands/passes/`.
///
/// `index.ts:7-22`: description getter verbatim (the no-reward variant, since
/// no cached referrer reward exists here) and an `isHidden` gate that keeps the
/// command out of sight until a cached eligibility is present. `call()`
/// (`passes.tsx:7-23`) takes no arguments and marks the first visit so the
/// upsell stops; that write is real here. The dialog's pass counts and
/// referral link come from `src/services/api/referral.js`, which has no Rust
/// port, so the dialog's not-available text is what the CLI reports.
pub fn passes_text(state: &SlashState) -> Result<String> {
    if state.non_interactive {
        bail!("/passes is unavailable in a non-interactive session; it opens the guest-pass dialog")
    }
    let mut config = state.read_config()?;
    if config
        .get("hasVisitedPasses")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        config.insert("hasVisitedPasses".to_owned(), serde_json::Value::Bool(true));
        state.write_config(&config)?;
    }
    Ok(
        "Guest passes are not currently available.\nThe Rust CLI does not call the referral service (src/services/api/referral.js), so eligibility, pass counts, and the referral link are not fetched."
            .to_owned(),
    )
}

/// A boolean field of the persisted account record, the shape
/// `getOauthAccountInfo()` exposes to `/rate-limit-options`.
fn account_bool(state: &SlashState, key: &str) -> bool {
    state
        .oauth_account_record()
        .and_then(|value| {
            let account = value.get("account").cloned().unwrap_or(value);
            account.get(key).and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
}

/// `/rate-limit-options` — legacy `src/commands/rate-limit-options/`.
///
/// `index.ts:4-17`: description verbatim, `isEnabled` = claude.ai subscriber,
/// and `isHidden: true` (internal). The menu (`rate-limit-options.tsx:24-206`)
/// collects its labels from local account facts; the extra-usage labels that
/// depend on the live overage state (`claudeAiLimits`) cannot be resolved, so
/// the pre-overage wording is used and the gap is named. Selecting an option
/// needs the interactive menu, so the inventory is printed with the direct
/// commands to act on it.
pub fn rate_limit_options_text(state: &SlashState) -> Result<String> {
    if state.non_interactive {
        bail!(
            "/rate-limit-options is unavailable in a non-interactive session; it draws the selection menu"
        )
    }
    if state
        .credentials
        .as_ref()
        .and_then(|credentials| credentials.oauth_token.as_ref())
        .is_none()
    {
        bail!("/rate-limit-options requires a Claude.ai account. Please run /login to sign in.")
    }
    let subscription = subscription_type(state);
    let is_max_20x = subscription == "max"
        && state.stored_account_field("rateLimitTier").as_deref() == Some("default_claude_max_20x");
    let is_team_or_enterprise = matches!(subscription.as_str(), "team" | "enterprise");
    // `buyFirst` is the GrowthBook flag `tengu_jade_anvil_4` with a `false`
    // default, so the cancel option leads (`rate-limit-options.tsx:52,114-134`).
    let mut lines = vec![
        "What do you want to do?".to_owned(),
        "Stop and wait for limit to reset".to_owned(),
    ];
    if !state.gates.extra_usage_disabled && is_overage_provisioning_allowed(state) {
        let needs_to_request_from_admin =
            is_team_or_enterprise && !has_claude_ai_billing_access(state);
        lines.push(if needs_to_request_from_admin {
            // `isOverageState` needs the live limit state; the pre-overage
            // admin label is the one that does not.
            "Request extra usage".to_owned()
        } else if account_bool(state, "hasExtraUsageEnabled") {
            "Add funds to continue with extra usage".to_owned()
        } else {
            "Switch to extra usage".to_owned()
        });
    }
    // The upgrade option keeps the `upgrade.isEnabled()` gate of
    // `src/commands/upgrade/index.ts:10-13`, and legacy reads it with
    // `isEnvTruthy` (only {1,true,yes,on}, `index.ts:11`), so the presence
    // helper would hide this line on `DISABLE_UPGRADE_COMMAND=2` where legacy
    // still shows it. Same rule as `extraUsage.isEnabled()` above, which is the
    // other leg of `rate-limit-options.tsx:58,84`.
    if !is_max_20x
        && !is_team_or_enterprise
        && !crate::config::env_truthy("DISABLE_UPGRADE_COMMAND")
    {
        lines.push("Upgrade your plan".to_owned());
    }
    lines.push(
        "The Rust CLI prints the option inventory; run /upgrade or /extra-usage directly to act on one."
            .to_owned(),
    );
    Ok(lines.join("\n"))
}

/// `/brief` — legacy `src/commands/brief.ts`.
///
/// Description verbatim (`brief.ts:50`). Legacy toggles `isBriefOnly` and the
/// Brief tool, gated on `isBriefEntitled()`: a non-entitled account gets the
/// gated text verbatim (`brief.ts:76-79`). The Rust CLI ships no Brief tool,
/// so an entitled session is refused instead of claiming a toggle that would
/// change nothing in the tool list.
pub fn brief_text(state: &SlashState) -> Result<String> {
    if state.non_interactive {
        bail!(
            "/brief is unavailable in a non-interactive session; it toggles the session's brief-only mode"
        )
    }
    if !state.gates.brief_entitled {
        return Ok("Brief tool is not enabled for your account".to_owned());
    }
    bail!(
        "/brief cannot toggle brief-only mode: the Rust CLI ships no Brief tool, so the tool list would not change"
    )
}

/// `/mobile` (aliases `ios`, `android`) — legacy `src/commands/mobile/mobile.tsx`.
///
/// Class B: both store URLs, the control hints and the QR pane are legacy's.
/// The matrix comes from `rust::qr` (qrcode@1.5.4's v1–5 / EC L, Numeric+Byte
/// split, mask scoring and utf8 half-block renderer); both store URLs are v4.
/// A URL outside that range prints the link instead of a wrong code.
///
/// The platform comes from the name the user typed, never from an argument:
/// legacy `mobile.tsx:271` is `call(onDone)` — arity 1, with no `argumentHint`
/// (`src/commands/mobile/index.ts`) — so legacy cannot receive `/mobile android`
/// as an option at all (`.tmp-slash-probe2/arity-out.json`). `ios` and `android`
/// are real legacy *aliases* (`index.ts` `aliases: ['ios', 'android']`), which is
/// why selecting through the command name is parity while selecting through a
/// positional argument was not. An argument is now refused instead of parsed.
pub fn mobile_text(state: &SlashState, command: &str, argument: &str) -> Result<String> {
    const IOS_URL: &str = "https://apps.apple.com/app/claude-by-anthropic/id6473753684";
    const ANDROID_URL: &str = "https://play.google.com/store/apps/details?id=com.anthropic.claude";
    if !argument.trim().is_empty() {
        bail!(
            "/mobile does not accept arguments: legacy /mobile takes none \
             (src/commands/mobile/mobile.tsx:271 is call(onDone)). Pick the store with the \
             command name instead: /ios or /android."
        );
    }
    // Legacy starts the dialog on iOS (`useState<Platform>('ios')`,
    // mobile.tsx:29) and switches only through the real `ios` / `android`
    // aliases, so the alias — not a positional argument — selects the platform.
    let platform = match command {
        "android" => "android",
        _ => "ios",
    };
    let url = if platform == "ios" {
        IOS_URL
    } else {
        ANDROID_URL
    };
    let mut lines = vec![format!("Claude mobile app — {platform}")];
    if state.non_interactive {
        lines.push(url.to_owned());
        lines.push(String::new());
        lines.push(
            "A piped run cannot draw the QR pane, so only the store link is printed.".to_owned(),
        );
    } else {
        // `qrcode@1.5.4` at level L. The encoder covers versions 1–5 (single
        // block); both store URLs land in v4, so the pane is byte-identical
        // there. A URL outside that range falls back to the link rather than
        // drawing a code that would scan as something else.
        match crate::qr::render_utf8(url) {
            Some(code) => {
                lines.push(String::new());
                lines.push(code);
            }
            None => lines.push(
                "This URL is outside the Rust QR encoder's version range (1–5); open the link below."
                    .to_owned(),
            ),
        }
        lines.push(String::new());
        lines.push(url.to_owned());
        lines.push(String::new());
        lines.push("tab to switch ios / android, esc to close".to_owned());
    }
    Ok(lines.join("\n"))
}

/// `/install [latest|stable|<version>] [--force]` — legacy
/// `src/commands/install.tsx`, which drives `installLatest`/`checkInstall` from
/// `src/utils/nativeInstaller`.
///
/// Class A for the local half: the running binary really is installed into the
/// same destination `codeness install` uses, and the legacy completion string is
/// reported. Class C for the remote half: choosing a specific release needs the
/// download endpoint, so an explicit version is refused instead of quietly
/// installing whatever is already on disk.
pub fn install_text(state: &SlashState, argument: &str) -> Result<String> {
    let mut force = false;
    let mut target: Option<String> = None;
    for token in argument.split_whitespace() {
        match token {
            "--force" => force = true,
            "--local" => {}
            "latest" | "stable" => {
                if target.is_some() {
                    bail!("usage: /install [latest|stable|<version>] [--force]");
                }
                target = Some(token.to_owned());
            }
            value if value.starts_with("--") => bail!(
                "usage: /install [latest|stable|<version>] [--force] (unknown option {value})"
            ),
            value => {
                if target.is_some() {
                    bail!("usage: /install [latest|stable|<version>] [--force]");
                }
                target = Some(value.to_owned());
            }
        }
    }
    if let Some(target) = target.as_deref()
        && target != "latest"
        && target != "stable"
    {
        bail!(
            "/install {target} is unavailable: the Rust CLI cannot download a specific version from the release endpoint. Run /install to install the binary this session is already running."
        );
    }
    let source = std::env::current_exe().context("could not locate the current codeness binary")?;
    let destination_dir = state
        .install_dir
        .clone()
        .or_else(|| crate::config::home_dir().map(|path| path.join(".local").join("bin")))
        .context("cannot locate an install directory; set CODENESS_INSTALL_DIR")?;
    let name = if cfg!(windows) {
        "codeness.exe"
    } else {
        "codeness"
    };
    let destination = destination_dir.join(name);
    if destination.exists() && same_file(&source, &destination) && !force {
        return Ok(format!(
            "Already up to date.\n{}\nRun `/install --force` to reinstall over it.",
            destination.display()
        ));
    }
    install_binary_from(&source, &destination, force)?;
    let mut lines = vec![
        "Claude Code installation completed successfully".to_owned(),
        format!("installed: {}", destination.display()),
        format!("version: CodeNess {}", env!("CARGO_PKG_VERSION")),
    ];
    if let Some(target) = target.as_deref() {
        lines.push(format!("Requested channel: {target}"));
    }
    if !on_path(&destination) {
        lines.push(format!(
            "Add {} to your PATH so the installed binary is the one that runs.",
            destination_dir.display()
        ));
    }
    Ok(lines.join("\n"))
}

fn same_file(left: &std::path::Path, right: &std::path::Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn on_path(binary: &std::path::Path) -> bool {
    let Some(directory) = binary.parent() else {
        return false;
    };
    let wanted = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter_map(|entry| std::fs::canonicalize(entry).ok())
        .any(|entry| entry == wanted)
}

/// Legacy's enable confirmation, `Voice mode enabled. Hold ${key} to
/// record.${langNote}` (`src/commands/voice/voice.ts:147-149`).
///
/// The key comes from the binding table, so a `keybindings.json` rebind changes
/// the sentence the same way legacy's `getShortcutDisplay` does. The table only
/// carries the row while [`crate::voice::gates::voice_allowed`] is on, which is
/// always true on the enable path; the fallback is the default chord itself.
///
/// `langNote` is [`crate::voice::language::enable_note`], which carries the
/// leading space and the counter write legacy performs at `:126-146`: the
/// unsupported-language fallback sentence, or the dictation-language hint for
/// the first two enables of a resolved language.
pub fn voice_enabled_text(state: &SlashState) -> String {
    let language = state.user_setting("language");
    let note = crate::voice::language::enable_note(
        &state.voice_language_settings(),
        language.as_ref().and_then(serde_json::Value::as_str),
    );
    format!(
        "Voice mode enabled. Hold {} to record.{note}",
        voice_push_to_talk_display()
    )
}

fn voice_push_to_talk_display() -> String {
    use crate::tty::keybindings;

    let bindings = keybindings::default_bindings();
    let stroke = bindings
        .iter()
        .rev()
        .find(|binding| binding.action.as_deref() == Some("voice:pushToTalk"))
        .and_then(|binding| binding.chord.first());
    match stroke {
        Some(stroke) => {
            keybindings::keystroke_to_display_string(stroke, keybindings::current_platform())
        }
        None => keybindings::keystroke_to_display_string(
            &keybindings::parse_keystroke("meta+k"),
            keybindings::current_platform(),
        ),
    }
}

/// `/voice` — legacy `src/commands/voice/voice.ts`.
///
/// Class A for the setting: the toggle really flips `voiceEnabled` in the user
/// source and keeps the legacy confirmation strings. Class B for the stream:
/// enabling preflights the OAuth bearer and the `voice_stream` base URL through
/// [`crate::voice::gates`], and [`crate::voice::stt`] is the blocking client.
/// Class B for capture too: the enable arm runs legacy's microphone preflight
/// (`voice.ts:56-112`) through [`crate::voice::session::preflight`], which is
/// also where the capture backend reports in — a machine that cannot record
/// gets legacy's own reason string and the setting stays untouched.
/// [`voice_text`] with the microphone preflight injected.
///
/// The preflight is a parameter so a test can answer `Ready` / `Unavailable` /
/// `Denied` without a sound card, a Windows privacy-store value or a remote
/// session: the production entry point above is the only caller that passes
/// [`crate::voice::session::preflight`].
pub fn voice_text(state: &SlashState, argument: &str) -> Result<String> {
    voice_text_with_preflight(state, argument, crate::voice::session::preflight)
}

fn voice_text_with_preflight(
    state: &SlashState,
    argument: &str,
    preflight: impl Fn() -> crate::voice::session::CapturePreflight,
) -> Result<String> {
    // Shape is validated before entitlement, and deliberately above the two
    // gates below. Those gates `return Ok(...)` rather than `bail!`, so with
    // the check underneath them `/voice on` answered "Voice mode requires a
    // Claude.ai account" on an unentitled session and "Voice mode is not
    // available" on a gated one — the argument was silently ignored, which is
    // the one outcome this repo's slash handlers are not allowed to produce
    // (`slash.rs:478-480`). Legacy `src/commands/voice/voice.ts:16` is
    // `call: LocalCommandCall = async () => {...}` — arity 0, and no
    // `argumentHint` — so legacy cannot see a typed argument at all
    // (`.tmp-slash-probe2/arity-out.json`): `/voice on` was invented surface
    // that silently turned the toggle into a two-token parser. A bare toggle is
    // the whole command, so anything else is refused rather than parsed, and
    // that refusal must not depend on the session's entitlements.
    if !argument.trim().is_empty() {
        bail!(
            "/voice does not accept arguments: legacy /voice is a bare toggle with no options \
             (src/commands/voice/voice.ts:16 takes no parameter)"
        );
    }
    if !state.first_party_oauth() {
        return Ok(
            "Voice mode requires a Claude.ai account. Please run /login to sign in.".to_owned(),
        );
    }
    if !state.gates.voice_allowed {
        return Ok("Voice mode is not available.".to_owned());
    }
    let enabled = state
        .user_setting("voiceEnabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let requested = !enabled;
    if requested {
        // Legacy's enable arm checks `isVoiceStreamAvailable()` *before*
        // writing `voiceEnabled` (`voice.ts:56-63`), so a session without a
        // usable bearer gets the login hint and the setting stays untouched.
        let resolved = state
            .credentials
            .as_ref()
            .and_then(|credentials| credentials.oauth_token.as_deref());
        if crate::voice::gates::access_token(resolved, &state.config_home).is_none() {
            return Ok(crate::voice::gates::LOGIN_HINT.to_owned());
        }
        // Same preflight for the endpoint legacy would dial: a base URL that
        // cannot become a `ws://`/`wss://` URL must not enable a mode whose
        // whole point is that socket.
        let base_url = crate::voice::gates::stream_base_url()?;
        let language_setting = state.user_setting("language");
        let language = crate::voice::language::normalize_language(
            language_setting
                .as_ref()
                .and_then(serde_json::Value::as_str),
        );
        let _stream_url = crate::voice::protocol::stream_url(
            &base_url,
            &crate::voice::protocol::StreamOptions {
                language: &language.code,
                keyterms: &[],
                nova3: false,
            },
        );
        // Microphone preflight. Legacy probes recordability and the OS
        // permission *before* writing `voiceEnabled` (`voice.ts:64-112`), so a
        // machine that cannot record is told legacy's own reason and the
        // setting stays off rather than switching the user into a mode whose
        // key does nothing.
        match preflight() {
            crate::voice::session::CapturePreflight::Ready => {}
            crate::voice::session::CapturePreflight::Unavailable(reason) => return Ok(reason),
            crate::voice::session::CapturePreflight::Denied => {
                return Ok(crate::voice::session::microphone_denied_text());
            }
        }
    }
    state.update_user_settings(&serde_json::json!({ "voiceEnabled": requested }))?;
    // Only after the write succeeded. The TUI's push-to-talk gate reads this
    // process mirror (`voice::gates::process_voice_user_intent`) because the
    // setting itself is never read there — before this, `/voice` off left the
    // chord live for the rest of the session, which is legacy's `userIntent`
    // term of `useVoiceEnabled()` being ignored.
    crate::voice::gates::set_process_voice_user_intent(requested);
    if !requested {
        return Ok("Voice mode disabled.".to_owned());
    }
    Ok(voice_enabled_text(state))
}

/// `/web-setup` — legacy `src/commands/remote-setup/index.ts` +
/// `remote-setup.tsx` + `api.ts` (388 L total).
///
/// Class A for the check cascade and its four legacy messages: the login and
/// GitHub-CLI probes are real spawns (`gh auth token`, the same command
/// `ghAuthStatus.ts:26-28` runs with `stdout: 'ignore'` so the token never
/// enters the process), and the three failure arms print legacy's `onDone`
/// strings verbatim (`remote-setup.tsx:98`, `:108`, `:62-73`, `:150`).
/// Class C for the confirm dialog: legacy shows Continue/Cancel
/// (`remote-setup.tsx:159-182`) and uploads the GitHub token only after
/// Continue, so this prints the dialog's text verbatim and uploads nothing —
/// `web_setup::upload_github_token` implements the Continue branch behind its
/// send seams, and the org-UUID source is now
/// `SlashCredentials::organization_uuid` (resolved via
/// `remote_trigger::resolve_organization_uuid` over the persisted account
/// record; the profile-fetch fallback in `client.ts:446-455` is not reachable
/// from that seam).
pub fn web_setup_text(state: &SlashState, argument: &str) -> Result<String> {
    // Legacy filters the command out of a headless run before dispatch
    // (`supportsNonInteractive` is unset, index.ts:19), so there is no legacy
    // error text to copy; the wording follows `chrome_text`'s.
    if state.non_interactive {
        bail!(
            "/web-setup is unavailable in a non-interactive session; it runs a GitHub connect dialog"
        );
    }
    // `availability: ['claude-ai']` (index.ts:10) -> `isClaudeAISubscriber()`
    // (src/commands.ts:429-431), the same reduction `chrome_text` applies.
    if !state.first_party_oauth() {
        bail!(
            "/web-setup is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/remote-setup/index.ts:10 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    // `isEnabled` (index.ts:13-16): the GrowthBook flag and the org policy
    // are both unreadable here; see `SlashGates::web_setup_allowed`.
    if !state.gates.web_setup_allowed {
        bail!(
            "/web-setup is unavailable: the command is gated by the GrowthBook flag tengu_cobalt_lantern and the allow_remote_sessions org policy (src/commands/remote-setup/index.ts:13-19), which the Rust CLI cannot read. Set CODENESS_WEB_SETUP_ALLOWED=1 to run the local checks."
        );
    }
    let code_url = crate::web_setup::code_web_url(crate::web_setup::CLAUDE_AI_ORIGIN);
    let onboarding_url = format!("{code_url}/onboarding?step=alt-auth");
    // remote-setup.tsx:90-117 — `checkLoginState().then(...)`. The probe
    // order matters: a signed-out user runs no gh spawn, an unauthenticated
    // gh runs no piped token spawn (`check_login_state_ordered` pins that).
    // `first_party_oauth` stands in for `isSignedIn()` (api.ts:171-178):
    // both ask for first-party OAuth credentials; legacy additionally
    // requires the org UUID through prepareApiRequest (api.ts:59), which
    // `SlashCredentials::organization_uuid` now sources via the
    // `remote_trigger::resolve_organization_uuid` seam. The profile-fetch
    // fallback (`client.ts:446-455`) remains out of that seam.
    match crate::web_setup::check_login_state_ordered(
        state.first_party_oauth(),
        crate::web_setup::gh_auth_status,
        crate::web_setup::gh_auth_token_value,
    ) {
        crate::web_setup::CheckResult::NotSignedIn => {
            Ok("Not signed in to Claude. Run /login first.".to_owned())
        }
        crate::web_setup::CheckResult::GhNotInstalled => Ok(format!(
            "GitHub CLI not found. Install it via https://cli.github.com/, then run `gh auth login`, or connect GitHub on the web: {onboarding_url}"
        )),
        crate::web_setup::CheckResult::GhNotAuthenticated => Ok(format!(
            "GitHub CLI not authenticated. Run `gh auth login` and try again, or connect GitHub on the web: {onboarding_url}"
        )),
        crate::web_setup::CheckResult::HasGhToken(token) => {
            // remote-setup.tsx:159-182 — the `<Select>`'s two arms. The text
            // front end renders no dialog, so Continue is an explicit argument
            // instead of a keystroke.
            if !matches!(argument.trim(), "continue" | "--continue" | "send") {
                return Ok(format!(
                    "Connect Claude on the web to GitHub?\n\n\
                     Claude on the web requires connecting to your GitHub account to clone and push code on your behalf.\n\
                     Your local credentials are used to authenticate with GitHub\n\n\
                     Pass /web-setup continue to upload this token (remote-setup.tsx:159-182)."
                ));
            }
            let credentials = state.credentials.as_ref();
            let bearer = credentials.and_then(|c| c.oauth_token.as_deref());
            let org_uuid = credentials.and_then(|c| c.organization_uuid.as_deref());
            let creds = crate::teleport::prepare_api_request(bearer, org_uuid);
            // api.ts:102-109 — a failed environments fetch reads as "none".
            let environments = match (bearer, org_uuid) {
                (Some(access_token), Some(uuid)) if !uuid.is_empty() => {
                    match crate::teleport::TeleportClient::new() {
                        Ok(client) => crate::teleport::fetch_environments(
                            &client,
                            crate::teleport::PROD_BASE_API_URL,
                            access_token,
                            uuid,
                            |_| {},
                        ),
                        Err(error) => Err(error.to_string()),
                    }
                }
                _ => Err("not signed in".to_owned()),
            };
            let transport = crate::web_setup::WebSetupHttp::new()?;
            Ok(crate::web_setup::continue_web_setup(
                &token,
                creds,
                environments,
                crate::teleport::PROD_BASE_API_URL,
                &code_url,
                &transport,
            ))
        }
    }
}

/// `/fast [on|off]` — legacy `src/commands/fast/fast.tsx`.
///
/// Class A for the setting; Class C for the entitlement. The toggle is
/// persisted and confirmed with the legacy strings, while the org fast-mode
/// status, the cooldown clock and the model switch come from the platform API
/// and the session model resolver, so turning it on names them instead of
/// printing a bare "Fast mode ON".
///
/// The accept set is exactly legacy's: `args.trim().toLowerCase()`, and only
/// the literals `on` and `off` take the shortcut (`fast.tsx:257-262`). Every
/// other argument — `enable`, `true`, `show`, and the empty one of a bare
/// `/fast` — falls through to the `FastModePicker` (`fast.tsx:263-267`) and so
/// must not flip the setting; with no dialog to render, the picker's opening
/// state is reported instead.
pub fn fast_text(state: &SlashState, argument: &str) -> Result<String> {
    if state.gates.fast_mode_disabled {
        // Legacy drops the command from the registry entirely
        // (`isEnabled: isFastModeEnabled`), so invoking it is an error.
        bail!("/fast is unavailable: fast mode is disabled by CLAUDE_CODE_DISABLE_FAST_MODE");
    }
    // `availability: ['claude-ai', 'console']`
    // (`src/commands/fast/index.ts:14`). Either leg admits; the check runs
    // after `fast_mode_disabled` so the disabled message pins as before —
    // both are registry filters and an ineligible user sees neither command
    // nor the other in legacy, so the precedence is unobservable there.
    if !state.meets_availability(&["claude-ai", "console"]) {
        bail!(
            "/fast is unavailable: it requires a Claude.ai account (availability ['claude-ai', 'console'], src/commands/fast/index.ts:14 -> meetsAvailabilityRequirement, src/commands.ts:429-448)."
        );
    }
    let current = state
        .user_setting("fastMode")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let requested = match argument.trim().to_ascii_lowercase().as_str() {
        "on" => true,
        "off" => false,
        _ => {
            return Ok(format!(
                "Fast mode is {} · {FAST_MODE_PICKER_GAP}",
                if current { "ON" } else { "OFF" }
            ));
        }
    };
    if requested == current {
        return Ok(if requested {
            format!("Kept Fast mode ON · {FAST_MODE_GAP_NOTE}")
        } else {
            "Kept Fast mode OFF".to_owned()
        });
    }
    state.update_user_settings(&serde_json::json!({ "fastMode": requested }))?;
    if !requested {
        return Ok("Fast mode OFF".to_owned());
    }
    Ok(format!("Fast mode ON · {FAST_MODE_GAP_NOTE}"))
}

/// The argument legacy `/fast` answers with a dialog: every value outside
/// `on`/`off` renders the `FastModePicker` (`fast.tsx:263-267`), an interactive
/// dialog the Rust CLI has no seam for.
const FAST_MODE_PICKER_GAP: &str = "the interactive Fast mode picker (src/commands/fast/fast.tsx:263-267) is not available in this client; use /fast on or /fast off";

/// The part of the legacy fast-mode picker the Rust CLI cannot compute.
const FAST_MODE_GAP_NOTE: &str = "the org entitlement check and cooldown clock were not queried and the session model was not switched";

/// Fast mode is displayed through its capability role.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const FAST_MODE_MODEL_DISPLAY: &str = "Quality";

/// Legacy `FastModeDisabledReason` (`fastMode.ts:336-341`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum FastModeDisabledReason {
    Free,
    Preference,
    ExtraUsageDisabled,
    NetworkError,
    Unknown,
}

impl FastModeDisabledReason {
    /// The API's `reason` value; every unlisted string is `unknown`
    /// (`fastMode.ts:528-533`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn from_wire(reason: &str) -> Self {
        match reason {
            "free" => Self::Free,
            "preference" => Self::Preference,
            "extra_usage_disabled" => Self::ExtraUsageDisabled,
            "network_error" => Self::NetworkError,
            _ => Self::Unknown,
        }
    }
}

/// Legacy `getDisabledReasonMessage` (`fastMode.ts:46-66`). `oauth` is
/// `getClaudeAIOAuthTokens() !== null`, which only changes the `free` copy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fast_mode_disabled_reason_message(
    reason: FastModeDisabledReason,
    oauth: bool,
) -> &'static str {
    match reason {
        FastModeDisabledReason::Free if oauth => "Fast mode requires a paid subscription",
        FastModeDisabledReason::Free => {
            "Fast mode unavailable during evaluation. Please purchase credits."
        }
        FastModeDisabledReason::Preference => "Fast mode has been disabled by your organization",
        FastModeDisabledReason::ExtraUsageDisabled => {
            "Fast mode requires extra usage billing · /extra-usage to enable"
        }
        FastModeDisabledReason::NetworkError => {
            "Fast mode unavailable due to network connectivity issues"
        }
        FastModeDisabledReason::Unknown => "Fast mode is currently unavailable",
    }
}

/// Legacy `getOverageDisabledMessage` (`fastMode.ts:288-318`); the `default`
/// arm covers every reason the enum does not name, including `null`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fast_mode_overage_disabled_message(reason: Option<&str>) -> &'static str {
    match reason {
        Some("out_of_credits") => "Fast mode disabled · extra usage credits exhausted",
        Some("org_level_disabled" | "org_service_level_disabled") => {
            "Fast mode disabled · extra usage disabled by your organization"
        }
        Some("org_level_disabled_until") => "Fast mode disabled · extra usage spending cap reached",
        Some("member_level_disabled") => {
            "Fast mode disabled · extra usage disabled for your account"
        }
        Some(
            "seat_tier_level_disabled" | "seat_tier_zero_credit_limit" | "member_zero_credit_limit",
        ) => "Fast mode disabled · extra usage not available for your plan",
        Some("overage_not_provisioned" | "no_limits_configured") => {
            "Fast mode requires extra usage billing · /extra-usage to enable"
        }
        _ => "Fast mode disabled · extra usage not available",
    }
}

/// Legacy `isOutOfCreditsReason` (`fastMode.ts:320-322`): the two reasons that
/// leave fast mode enabled after an overage rejection.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fast_mode_out_of_credits(reason: Option<&str>) -> bool {
    matches!(reason, Some("org_level_disabled_until" | "out_of_credits"))
}

/// The inputs `getFastModeUnavailableReason` reads (`fastMode.ts:69-138`).
/// GrowthBook's `tengu_penguins_off` and `tengu_marble_sandcastle` have no
/// Rust reader, so they are supplied by the caller; the remaining fields are
/// the session facts the real predicate asks the platform for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FastModeEntitlement<'a> {
    pub enabled: bool,
    pub statsig_reason: Option<&'a str>,
    pub native_bundle: bool,
    pub marble_sandcastle: bool,
    pub agent_sdk: bool,
    pub flag_fast_mode: bool,
    pub first_party: bool,
    pub org_disabled: Option<(FastModeDisabledReason, bool)>,
    pub skip_network_errors: bool,
}

/// Legacy `getFastModeUnavailableReason` (`fastMode.ts:69-138`): the Statsig
/// reason wins, then the native-bundle flag, the Agent SDK exemption, the
/// first-party provider requirement, and finally the org check. A
/// `network_error`/`unknown` org failure is bypassed by
/// `CLAUDE_CODE_SKIP_FAST_MODE_NETWORK_ERRORS`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fast_mode_unavailable_reason(input: &FastModeEntitlement<'_>) -> Option<String> {
    if !input.enabled {
        return Some("Fast mode is not available".to_owned());
    }
    if let Some(reason) = input.statsig_reason {
        return Some(reason.to_owned());
    }
    if !input.native_bundle && input.marble_sandcastle {
        return Some("Fast mode requires the native binary · Install from: https://claude.com/product/claude-code".to_owned());
    }
    if input.agent_sdk && !input.flag_fast_mode {
        return Some("Fast mode is not available in the Agent SDK".to_owned());
    }
    if !input.first_party {
        return Some("Fast mode is not available on Bedrock, Vertex, or Foundry".to_owned());
    }
    if let Some((reason, oauth)) = input.org_disabled {
        if matches!(
            reason,
            FastModeDisabledReason::NetworkError | FastModeDisabledReason::Unknown
        ) && input.skip_network_errors
        {
            return None;
        }
        return Some(fast_mode_disabled_reason_message(reason, oauth).to_owned());
    }
    None
}

/// Legacy `isAgentTeamsFlagSet()` (`agentSwarmsEnabled.ts:10-12`): an exact
/// argv entry, so `--agent-teams=true` does not opt in.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn agent_teams_flag_in_argv(argv: &[String]) -> bool {
    argv.iter().any(|argument| argument == "--agent-teams")
}

/// Legacy `isAgentSwarmsEnabled()` (`agentSwarmsEnabled.ts:28-39`). Ant builds
/// are always on; external builds need the env var or the flag **and** the
/// `tengu_amber_flint` killswitch, whose cached default is `true`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn agent_swarms_enabled(
    is_ant: bool,
    teams_env: Option<&str>,
    argv: &[String],
    killswitch: bool,
) -> bool {
    if is_ant {
        return true;
    }
    (teams_env.is_some_and(crate::config::is_env_truthy) || agent_teams_flag_in_argv(argv))
        && killswitch
}

/// Legacy `AgentTool.tsx:263`: the entitlement text an external user sees when
/// `team_name` is supplied while the gate above is closed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const AGENT_TEAMS_ENTITLEMENT_TEXT: &str = "Agent Teams is not yet available on your plan.";

/// Legacy `getPlatform()`'s set (`platform.ts:8-10`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum DesktopPlatform {
    Macos,
    Windows,
    Wsl,
    Linux,
    Unknown,
}

impl DesktopPlatform {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Wsl => "wsl",
            Self::Linux => "linux",
            Self::Unknown => "unknown",
        }
    }
}

/// Legacy `SUPPORTED_PLATFORMS` (`claudeDesktop.ts:6`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const CLAUDE_DESKTOP_SUPPORTED_PLATFORMS: &[DesktopPlatform] =
    &[DesktopPlatform::Macos, DesktopPlatform::Wsl];

/// Legacy `getClaudeDesktopConfigPath` (`claudeDesktop.ts:14-83`). The Windows
/// arm is the WSL probe: `USERPROFILE` is rewritten to `/mnt/c/...` and must
/// exist; otherwise the `/mnt/c/Users` scan runs. `home` is injected so the
/// macOS path is testable on every host.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn claude_desktop_config_path(
    platform: DesktopPlatform,
    home: &std::path::Path,
    userprofile: Option<&str>,
    exists: impl Fn(&std::path::Path) -> bool,
) -> Result<std::path::PathBuf, String> {
    if !CLAUDE_DESKTOP_SUPPORTED_PLATFORMS.contains(&platform) {
        return Err(format!(
            "Unsupported platform: {} - Claude Desktop integration only works on macOS and WSL.",
            platform.as_str()
        ));
    }
    if platform == DesktopPlatform::Macos {
        return Ok(home.join("Library/Application Support/Claude/claude_desktop_config.json"));
    }
    let Some(windows_home) = userprofile.filter(|value| !value.is_empty()) else {
        return Err(
            "Could not find Claude Desktop config file in Windows. Make sure Claude Desktop is installed on Windows."
                .to_owned(),
        );
    };
    let windows_home = windows_home.replace('\\', "/");
    let without_drive = windows_home
        .strip_prefix("C:")
        .or_else(|| windows_home.strip_prefix("c:"))
        .unwrap_or(&windows_home);
    let config_path = std::path::PathBuf::from(format!(
        "/mnt/c{without_drive}/AppData/Roaming/Claude/claude_desktop_config.json"
    ));
    if exists(&config_path) {
        return Ok(config_path);
    }
    Err(
        "Could not find Claude Desktop config file in Windows. Make sure Claude Desktop is installed on Windows."
            .to_owned(),
    )
}

/// Legacy `readClaudeDesktopMcpServers`'s parse half (`claudeDesktop.ts:95-140`):
/// keep the entries that satisfy `McpStdioServerConfigSchema` — `command` is a
/// non-empty string, `type` is absent or `stdio`, and `args`/`env` are dropped
/// unless well-typed. A non-object document or `mcpServers` yields no servers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn claude_desktop_mcp_servers(
    document: &serde_json::Value,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    let mut servers = std::collections::BTreeMap::new();
    let Some(mcp_servers) = document
        .get("mcpServers")
        .and_then(serde_json::Value::as_object)
    else {
        return servers;
    };
    for (name, server) in mcp_servers {
        let Some(server) = server.as_object() else {
            continue;
        };
        if server
            .get("type")
            .is_some_and(|kind| kind.as_str() != Some("stdio"))
        {
            continue;
        }
        if !server
            .get("command")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|command| !command.is_empty())
        {
            continue;
        }
        let valid_args = server
            .get("args")
            .map(|args| {
                args.as_array()
                    .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
            })
            .unwrap_or(true);
        let valid_env = server
            .get("env")
            .map(|env| {
                env.as_object()
                    .is_some_and(|values| values.values().all(|value| value.as_str().is_some()))
            })
            .unwrap_or(true);
        if !valid_args || !valid_env {
            continue;
        }
        servers.insert(name.clone(), serde_json::Value::Object(server.clone()));
    }
    servers
}

/// Legacy `imageStore.ts`'s directory (`getImageStoreDir`, `:23-25`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn image_store_dir(config_home: &std::path::Path, session_id: &str) -> std::path::PathBuf {
    config_home.join("image-cache").join(session_id)
}

/// Legacy `getImagePath` (`imageStore.ts:33-36`): the extension is the media
/// type's second `/`-separated segment, with an empty or missing segment
/// falling back to `png` (JS `||`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn image_store_path(
    config_home: &std::path::Path,
    session_id: &str,
    image_id: u64,
    media_type: Option<&str>,
) -> std::path::PathBuf {
    let extension = media_type
        .and_then(|media_type| media_type.split('/').nth(1))
        .filter(|extension| !extension.is_empty())
        .unwrap_or("png");
    image_store_dir(config_home, session_id).join(format!("{image_id}.{extension}"))
}

/// Legacy `MAX_STORED_IMAGE_PATHS` (`imageStore.ts:12`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_STORED_IMAGE_PATHS: usize = 200;

/// Legacy `evictOldestIfAtCap` + `storedImagePaths.set`
/// (`imageStore.ts:135-154`): eviction runs **before** the insert, so an
/// update at the cap still drops the oldest entry, and a repeated id keeps its
/// original position because a JS `Map` update does not reorder.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remember_stored_image_path(cache: &mut Vec<(u64, String)>, image_id: u64, path: String) {
    while cache.len() >= MAX_STORED_IMAGE_PATHS {
        if cache.is_empty() {
            break;
        }
        cache.remove(0);
    }
    match cache.iter_mut().find(|(id, _)| *id == image_id) {
        Some(entry) => entry.1 = path,
        None => cache.push((image_id, path)),
    }
}

/// Legacy `cleanupOldImageCaches` (`imageStore.ts:159-195`) over the base
/// directory: every session directory except the current one is removed, then
/// the base is removed when empty. Read failures are silent.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cleanup_old_image_caches(config_home: &std::path::Path, current_session: &str) {
    let base = config_home.join("image-cache");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == current_session {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
    if std::fs::read_dir(&base)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(&base);
    }
}

/// Legacy `screenshotClipboard.ts`'s success line (`:46`, `:75`, `:95`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SCREENSHOT_CLIPBOARD_SUCCESS: &str = "Screenshot copied to clipboard";

/// One clipboard invocation legacy tries, in order (`:52-99`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ClipboardCommand {
    pub program: String,
    pub args: Vec<String>,
}

/// Legacy `copyPngToClipboard` (`screenshotClipboard.ts:50-112`). macOS uses
/// `osascript` with the path's backslashes and quotes escaped; Linux tries
/// `xclip` then `xsel`; Windows uses PowerShell with single quotes doubled.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn screenshot_clipboard_commands(
    platform: DesktopPlatform,
    png_path: &str,
) -> Vec<ClipboardCommand> {
    match platform {
        DesktopPlatform::Macos => {
            let escaped = png_path.replace('\\', "\\\\").replace('"', "\\\"");
            vec![ClipboardCommand {
                program: "osascript".to_owned(),
                args: vec![
                    "-e".to_owned(),
                    format!(
                        "set the clipboard to (read (POSIX file \"{escaped}\") as «class PNGf»)"
                    ),
                ],
            }]
        }
        DesktopPlatform::Linux => vec![
            ClipboardCommand {
                program: "xclip".to_owned(),
                args: vec![
                    "-selection".to_owned(),
                    "clipboard".to_owned(),
                    "-t".to_owned(),
                    "image/png".to_owned(),
                    "-i".to_owned(),
                    png_path.to_owned(),
                ],
            },
            ClipboardCommand {
                program: "xsel".to_owned(),
                args: vec![
                    "--clipboard".to_owned(),
                    "--input".to_owned(),
                    "--type".to_owned(),
                    "image/png".to_owned(),
                ],
            },
        ],
        DesktopPlatform::Windows => vec![ClipboardCommand {
            program: "powershell".to_owned(),
            args: vec![
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                format!(
                    "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.Clipboard]::SetImage([System.Drawing.Image]::FromFile('{}'))",
                    png_path.replace('\'', "''")
                ),
            ],
        }],
        DesktopPlatform::Wsl | DesktopPlatform::Unknown => Vec::new(),
    }
}

/// Legacy's failure copy when no clipboard tool worked (`:88-91`, `:104`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn screenshot_clipboard_failure_message(platform: DesktopPlatform) -> String {
    match platform {
        DesktopPlatform::Linux => {
            "Failed to copy to clipboard. Please install xclip or xsel: sudo apt install xclip"
                .to_owned()
        }
        _ => format!(
            "Screenshot to clipboard is not supported on {}",
            platform.as_str()
        ),
    }
}

/// `/remote-env [list|set <name>|unset]` — legacy
/// `src/commands/remote-env/index.ts`, which renders
/// `RemoteEnvironmentDialog`.
///
/// Class B: the stored default really is read and written and the command keeps
/// legacy's subscriber gate. The environment catalogue comes from the claude.ai
/// remote-session API, which this CLI does not call, so the listing says that
/// rather than inventing entries.
pub fn remote_env_text(state: &SlashState, argument: &str) -> Result<String> {
    if !state.first_party_oauth() {
        bail!(
            "/remote-env is unavailable without a Claude.ai account; run /login first (legacy hides this command for API-key, Bedrock/Vertex and gateway deployments)"
        );
    }
    let environments = state
        .user_setting("remoteEnvironments")
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let tokens: Vec<&str> = argument.split_whitespace().collect();
    match tokens.as_slice() {
        [] | ["list"] | ["show"] => {
            let mut lines = vec![
                "Remote environment for teleport sessions".to_owned(),
                format!(
                    "default: {}",
                    state
                        .user_setting("defaultRemoteEnvironment")
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "(unset)".to_owned())
                ),
            ];
            if environments.is_empty() {
                lines.push("environments: none saved".to_owned());
            } else {
                lines.push("environments:".to_owned());
                for environment in &environments {
                    lines.push(format!(
                        "  - {}",
                        environment
                            .as_str()
                            .map(str::to_owned)
                            .or_else(|| environment
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned))
                            .unwrap_or_else(|| environment.to_string())
                    ));
                }
            }
            lines.push(String::new());
            lines.push(
                "The legacy picker lists environments from the claude.ai remote-session API, which the Rust CLI does not call; save one with `/remote-env set <name>`."
                    .to_owned(),
            );
            lines.push("Usage: /remote-env [list|set <name>|unset]".to_owned());
            Ok(lines.join("\n"))
        }
        [command, name, rest @ ..] if *command == "set" && rest.is_empty() => {
            let mut saved = environments;
            if !saved.iter().any(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("name").and_then(serde_json::Value::as_str))
                    == Some(*name)
            }) {
                saved.push(serde_json::json!({ "name": name }));
            }
            state.update_user_settings(&serde_json::json!({
                "remoteEnvironments": saved,
                "defaultRemoteEnvironment": *name,
            }))?;
            Ok(format!("Default remote environment set to {name}."))
        }
        [command] if *command == "unset" => {
            state.update_user_settings(&serde_json::json!({
                "defaultRemoteEnvironment": null,
            }))?;
            Ok("Default remote environment cleared.".to_owned())
        }
        [command, ..] => {
            bail!("usage: /remote-env [list|set <name>|unset] (unknown subcommand {command})")
        }
    }
}

/// `/privacy-settings` — legacy
/// `src/commands/privacy-settings/privacy-settings.tsx`.
///
/// Class B: the real claude.ai Grove round-trip is issued when legacy would
/// issue it — `GET /api/oauth/account/settings` to read
/// (src/services/api/grove.ts:64), with the OAuth bearer and the
/// `oauth-2025-04-20` beta header.
///
/// The command takes **no arguments**: `privacy-settings.tsx:7` is
/// `call(onDone)`, arity 1, so a typed argument is invisible to legacy and is
/// ignored here rather than parsed — there is no `/privacy-settings on|off`.
/// Legacy lets a user change the value only through a dialog
/// (`PrivacySettingsDialog` at `:52`, `GroveDialog` at `:56`); with no dialog
/// this reports the stored value and names that gap instead of writing a
/// setting nobody answered for.
///
/// Two legacy behaviours the port must not "improve" on:
/// * The command asks `isQualifiedForGrove()` **first** and prints the fallback
///   link without any API call when it says no
///   (privacy-settings.tsx:8-12). That check is cache-first and non-blocking:
///   with no cached Grove entry it fires a background fetch and returns false,
///   so the dialog is skipped this session (grove.ts:157-192).
/// * An API failure is never surfaced. `getGroveSettings` swallows every
///   rejection (grove.ts:75-83) and the command prints the same fallback link
///   (privacy-settings.tsx:14-18). So this command exits 0 on those paths.
pub fn privacy_settings_text(state: &SlashState, _argument: &str) -> Result<String> {
    const FALLBACK_MESSAGE: &str = "Review and manage your privacy settings at https://claude.ai/settings/data-privacy-controls";
    let token = match state.bearer() {
        Some(token) => token,
        None => return Ok(FALLBACK_MESSAGE.to_owned()),
    };
    if !is_qualified_for_grove(state) {
        return Ok(FALLBACK_MESSAGE.to_owned());
    }
    let endpoint = grove_settings_url(state);
    // Legacy `getGroveSettings` returns `{success:false}` without sending
    // anything when essential traffic only is set (grove.ts:55-57), which the
    // command renders as the same fallback link.
    if state.gates.essential_traffic_only {
        return Ok(FALLBACK_MESSAGE.to_owned());
    }
    let current = match grove_request(&endpoint, &token, None) {
        Ok(value) => value,
        // Legacy `!settingsResult.success` branch: fallback text, exit 0.
        Err(_) => return Ok(FALLBACK_MESSAGE.to_owned()),
    };
    let grove_enabled = current
        .get("grove_enabled")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    // `grove_enabled === null` means the terms were never answered, which legacy
    // routes to the Grove dialog; with no dialog the link is the honest output.
    if grove_enabled.is_null() {
        return Ok(FALLBACK_MESSAGE.to_owned());
    }
    Ok(format!(
        "{} · {PRIVACY_SETTINGS_DIALOG_GAP}",
        grove_status_line(grove_enabled.as_bool().unwrap_or(false))
    ))
}

/// Legacy `isQualifiedForGrove()` (src/services/api/grove.ts:157-192): a
/// consumer subscriber with an account record **and** a cached Grove config for
/// that account. A cache miss is what makes the command print its fallback
/// without waiting for the settings round trip; legacy also fires the notice
/// config fetch in the background.
///
/// On a miss legacy fires `fetchAndStoreGroveConfig` and still answers `false`
/// for the current call (`grove.ts:171-179`), so the dialog can only appear
/// from the next session's cache. The fetch is synchronous here because a
/// one-shot CLI has no session in which a fire-and-forget write could be
/// observed; it keeps the same return value and the same 3s timeout.
fn is_qualified_for_grove(state: &SlashState) -> bool {
    // `isConsumerSubscriber()` is the Pro/Max branch of the subscription type.
    if !matches!(subscription_type(state).as_str(), "pro" | "max") {
        return false;
    }
    let account_uuid = state
        .credentials
        .as_ref()
        .and_then(|value| value.account_uuid.clone())
        .or_else(|| state.stored_account_field("accountUuid"));
    let Some(account_uuid) = account_uuid else {
        return false;
    };
    let Some(cached) = grove_config_cache_entry(state, &account_uuid) else {
        fill_grove_config_cache(state, &account_uuid);
        return false;
    };
    // Legacy returns `cachedEntry.grove_enabled`, not merely "a cache entry
    // exists" (`grove.ts:187` and `:192`): a user who opted out stays out of
    // the dialog, and `/privacy-settings` prints its fallback link.
    cached
        .get("grove_enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Legacy `config.groveConfigCache[accountId]` (`grove.ts:168`).
fn grove_config_cache_entry(state: &SlashState, account_uuid: &str) -> Option<serde_json::Value> {
    let config = state.read_config().ok()?;
    let cache = config.get("groveConfigCache")?.as_object()?;
    cache.get(account_uuid).cloned()
}

/// Legacy `fetchAndStoreGroveConfig` (`grove.ts:198-225`): read
/// `GET /api/claude_code_grove`, keep only `grove_enabled`, and persist it
/// under `groveConfigCache[accountId]` with a timestamp. Every failure is
/// silent by design — Grove is a notification and is skipped during an outage.
fn fill_grove_config_cache(state: &SlashState, account_uuid: &str) {
    let Some(token) = state.bearer() else {
        return;
    };
    let endpoint = grove_notice_config_url(state);
    let Ok(value) =
        grove_request_with_timeout(&endpoint, &token, None, std::time::Duration::from_secs(3))
    else {
        return;
    };
    let Some(config) = GroveNoticeConfig::from_response(&value) else {
        return;
    };
    store_grove_config_cache(
        state,
        account_uuid,
        config.grove_enabled,
        now_millis() as i64,
    );
}

/// The persisted half of `fetchAndStoreGroveConfig` (`grove.ts:212-221`).
fn store_grove_config_cache(
    state: &SlashState,
    account_uuid: &str,
    grove_enabled: bool,
    timestamp: i64,
) {
    let Ok(mut document) = state.read_config() else {
        return;
    };
    let mut cache = document
        .get("groveConfigCache")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    cache.insert(
        account_uuid.to_owned(),
        serde_json::json!({ "grove_enabled": grove_enabled, "timestamp": timestamp }),
    );
    document.insert(
        "groveConfigCache".to_owned(),
        serde_json::Value::Object(cache),
    );
    let _ = state.write_config(&document);
}

/// Legacy `getGroveNoticeConfig`'s response mapping (`grove.ts:257-272`):
/// `grove_enabled` is read as-is; `domain_excluded` defaults to `false` and
/// `notice_is_grace_period` to `true`, and a missing `grove_enabled` is a
/// malformed response rather than a silent opt-out.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GroveNoticeConfig {
    grove_enabled: bool,
    domain_excluded: bool,
    notice_is_grace_period: bool,
    notice_reminder_frequency: Option<i64>,
}

impl GroveNoticeConfig {
    fn from_response(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            grove_enabled: value.get("grove_enabled")?.as_bool()?,
            domain_excluded: value
                .get("domain_excluded")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            notice_is_grace_period: value
                .get("notice_is_grace_period")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            notice_reminder_frequency: value
                .get("notice_reminder_frequency")
                .and_then(serde_json::Value::as_i64),
        })
    }
}

/// Legacy `onDone(\`"Help improve Claude" set to ${groveStatus}.\`)`
/// (src/commands/privacy-settings/privacy-settings.tsx:39-40).
fn grove_status_line(enabled: bool) -> String {
    format!(
        "\"Help improve Claude\" set to {}.",
        if enabled { "true" } else { "false" }
    )
}

/// Legacy lets a user change the value only through a dialog
/// (`privacy-settings.tsx:52` renders `PrivacySettingsDialog`, `:56` the
/// `GroveDialog` for users who have not answered the terms). The Rust CLI has
/// neither, so the command reports the stored value and names what is missing.
const PRIVACY_SETTINGS_DIALOG_GAP: &str = "changing it needs the privacy settings dialog (src/commands/privacy-settings/privacy-settings.tsx:52-56), which this client does not implement";

fn grove_api_base(state: &SlashState) -> String {
    state
        .config_string("baseURL")
        .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
        .map(|value| value.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| "https://api.anthropic.com".to_owned())
}

fn grove_settings_url(state: &SlashState) -> String {
    format!("{}/api/oauth/account/settings", grove_api_base(state))
}

fn grove_notice_config_url(state: &SlashState) -> String {
    format!("{}/api/claude_code_grove", grove_api_base(state))
}

/// One Grove settings round-trip: GET to read, PATCH to write. Errors carry the
/// diagnostic wording `validateModel`'s handler uses
/// (src/utils/model/validateModel.ts:96-140), so the wording stays consistent
/// across the API-bound commands.
///
/// Both methods carry the OAuth beta header: legacy builds the request headers
/// through `getAuthHeaders()` (`src/utils/http.ts:80-90`), which attaches
/// `oauth-2025-04-20` for a subscriber before the method is chosen.
fn grove_request(
    endpoint: &str,
    token: &str,
    patch: Option<serde_json::Value>,
) -> std::result::Result<serde_json::Value, String> {
    grove_request_with_timeout(endpoint, token, patch, std::time::Duration::from_secs(10))
}

fn grove_request_with_timeout(
    endpoint: &str,
    token: &str,
    patch: Option<serde_json::Value>,
    timeout: std::time::Duration,
) -> std::result::Result<serde_json::Value, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| format!("could not build the privacy request: {error}"))?;
    let url =
        reqwest::Url::parse(endpoint).map_err(|error| format!("invalid endpoint: {error}"))?;
    let request = match patch {
        None => client.get(url),
        Some(body) => client.patch(url).json(&body),
    };
    let response = request
        .header("anthropic-beta", "oauth-2025-04-20")
        .bearer_auth(token)
        .send()
        .map_err(|error| {
            format!("Network error. Please check your internet connection. ({error})")
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(if status.as_u16() == 401 || status.as_u16() == 403 {
            "Authentication failed. Please check your API credentials.".to_owned()
        } else {
            format!("API error: {status}")
        });
    }
    response
        .json::<serde_json::Value>()
        .map_err(|error| format!("unable to read the privacy settings response: {error}"))
}

/// Legacy `AccountSettings.grove_enabled !== null` (`grove.ts:294`). JS
/// separates a missing field (`undefined !== null` is true, so the user has
/// already chosen) from an explicit `null` (the terms are unanswered).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum GroveChoice {
    Missing,
    Unanswered,
    Chosen,
}

/// Legacy `getGroveSettings`'s response shape (`grove.ts:44-47`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct GroveAccountSettings {
    choice: GroveChoice,
    grove_notice_viewed_at: Option<String>,
}

impl GroveAccountSettings {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn from_response(value: &serde_json::Value) -> Self {
        Self {
            choice: match value.get("grove_enabled") {
                None => GroveChoice::Missing,
                Some(serde_json::Value::Null) => GroveChoice::Unanswered,
                Some(_) => GroveChoice::Chosen,
            },
            grove_notice_viewed_at: value
                .get("grove_notice_viewed_at")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        }
    }
}

/// The grace-period line `checkGroveForNonInteractive` writes to stderr
/// (`grove.ts:334-337`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GROVE_NOTICE_GRACE_MESSAGE: &str = "\nAn update to our Consumer Terms and Privacy Policy will take effect on October 8, 2025. Run `claude` to review the updated terms.\n\n";

/// The expired-grace line `checkGroveForNonInteractive` writes before
/// `gracefulShutdown(1)` (`grove.ts:341-345`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GROVE_NOTICE_ACTION_REQUIRED_MESSAGE: &str = "\n[ACTION REQUIRED] An update to our Consumer Terms and Privacy Policy has taken effect on October 8, 2025. You must run `claude` to review the updated terms.\n\n";

/// What the print-mode startup checker found. `action_required` is legacy's
/// `gracefulShutdown(1)` branch; the caller owns stderr and the exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct GroveStartupNotice {
    pub message: &'static str,
    pub action_required: bool,
}

/// Legacy `calculateShouldShowGrove` (`grove.ts:284-322`). `None` on either
/// input is the `{success:false}` API result; a failed call always hides the
/// dialog. `now_ms` is injected so the reminder-frequency branches are
/// testable without freezing the clock.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn calculate_should_show_grove(
    settings: Option<&GroveAccountSettings>,
    config: Option<&GroveNoticeConfig>,
    show_if_already_viewed: bool,
    now_ms: i64,
) -> bool {
    let (Some(settings), Some(config)) = (settings, config) else {
        return false;
    };
    if settings.choice != GroveChoice::Unanswered {
        return false;
    }
    if show_if_already_viewed {
        return true;
    }
    if !config.notice_is_grace_period {
        return true;
    }
    if let (Some(frequency), Some(viewed_at)) = (
        config.notice_reminder_frequency,
        settings.grove_notice_viewed_at.as_deref(),
    ) {
        let Some(viewed_ms) = grove_timestamp_ms(viewed_at) else {
            return false;
        };
        return (now_ms - viewed_ms).div_euclid(86_400_000) >= frequency;
    }
    settings.grove_notice_viewed_at.is_none()
}

/// `new Date(settings.grove_notice_viewed_at)` for the ISO shapes the API
/// sends. An unparseable value is legacy's `NaN`, which makes the day count
/// comparison false rather than treating the notice as never viewed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn grove_timestamp_ms(value: &str) -> Option<i64> {
    if let Ok(parsed) =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
    {
        return i64::try_from(parsed.unix_timestamp_nanos().div_euclid(1_000_000)).ok();
    }
    let date = time::Date::parse(
        value,
        &time::macros::format_description!("[year]-[month]-[day]"),
    )
    .ok()?;
    let midnight = date.midnight().assume_utc();
    midnight.unix_timestamp().checked_mul(1_000)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn grove_notice_viewed_url(state: &SlashState) -> String {
    format!(
        "{}/api/oauth/account/grove_notice_viewed",
        grove_api_base(state)
    )
}

/// Legacy `markGroveNoticeViewed` (`grove.ts:88-112`): a POST whose every
/// failure is silent. The response body is ignored.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn mark_grove_notice_viewed(state: &SlashState) {
    let Some(token) = state.bearer() else {
        return;
    };
    let endpoint = grove_notice_viewed_url(state);
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    else {
        return;
    };
    let Ok(url) = reqwest::Url::parse(&endpoint) else {
        return;
    };
    let _ = client
        .post(url)
        .json(&serde_json::json!({}))
        .header("anthropic-beta", "oauth-2025-04-20")
        .bearer_auth(token)
        .send();
}

/// Legacy `checkGroveForNonInteractive` (`grove.ts:323-348`), the print-mode
/// startup checker. Both calls are issued concurrently in legacy; the result
/// is the same two-input predicate, so this port issues them in sequence.
///
/// `None` means no notice: essential-traffic-only, no bearer, an API failure,
/// or the user already answered the terms. `action_required` carries the
/// expired-grace shutdown branch without exiting the process here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_grove_for_non_interactive(state: &SlashState) -> Option<GroveStartupNotice> {
    if state.gates.essential_traffic_only {
        return None;
    }
    let token = state.bearer()?;
    let settings = grove_request(&grove_settings_url(state), &token, None)
        .ok()
        .map(|value| GroveAccountSettings::from_response(&value));
    let config = grove_request_with_timeout(
        &grove_notice_config_url(state),
        &token,
        None,
        std::time::Duration::from_secs(3),
    )
    .ok()
    .and_then(|value| GroveNoticeConfig::from_response(&value));
    if !calculate_should_show_grove(
        settings.as_ref(),
        config.as_ref(),
        false,
        now_millis() as i64,
    ) {
        return None;
    }
    let config = config?;
    if config.notice_is_grace_period {
        mark_grove_notice_viewed(state);
        Some(GroveStartupNotice {
            message: GROVE_NOTICE_GRACE_MESSAGE,
            action_required: false,
        })
    } else {
        Some(GroveStartupNotice {
            message: GROVE_NOTICE_ACTION_REQUIRED_MESSAGE,
            action_required: true,
        })
    }
}

/// `/init` — legacy `OLD_INIT_PROMPT` (`src/commands/init.ts:10`), copied
/// byte-for-byte from the probed `-p /init` wire
/// (`.loop/parity-loop/probes/proto/legacy-slash-init.jsonl`, block 4; 1592 B).
/// The external build has no `NEW_INIT` gate, so this is the prompt every
/// `/init` invocation sends. It belongs here rather than in
/// `command_registry::init_prompt`, whose rewritten 703 B text was the
/// PROTO-007 divergence.
pub fn init_prompt() -> &'static str {
    r#"Please analyze this codebase and create a CLAUDE.md file, which will be given to future instances of Claude Code to operate in this repository.

What to add:
1. Commands that will be commonly used, such as how to build, lint, and run tests. Include the necessary commands to develop in this codebase, such as how to run a single test.
2. High-level code architecture and structure so that future instances can be productive more quickly. Focus on the "big picture" architecture that requires reading multiple files to understand.

Usage notes:
- If there's already a CLAUDE.md, suggest improvements to it.
- When you make the initial CLAUDE.md, do not repeat yourself and do not include obvious instructions like "Provide helpful error messages to users", "Write unit tests for all new utilities", "Never include sensitive information (API keys, tokens) in code or commits".
- Avoid listing every component or file structure that can be easily discovered.
- Don't include generic development practices.
- If there are Cursor rules (in .cursor/rules/ or .cursorrules) or Copilot rules (in .github/copilot-instructions.md), make sure to include the important parts.
- If there is a README.md, make sure to include the important parts.
- Do not make up information such as "Common Development Tasks", "Tips for Development", "Support and Documentation" unless this is expressly included in other files that you read.
- Be sure to prefix the file with the following text:

```
# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.
```"#
}

/// `/pr-comments [args]` — legacy `src/commands/pr_comments/index.ts`, a
/// `createMovedToPluginCommand` whose external-build prompt is a plain model
/// prompt. Class A: the prompt text is reproduced with the argument
/// interpolated the way legacy does (index.ts:13-46).
pub fn pr_comments_prompt(arguments: &str) -> String {
    let extra = if arguments.is_empty() {
        String::new()
    } else {
        format!("Additional user input: {arguments}")
    };
    let mut prompt = "You are an AI assistant integrated into a git-based version control system. Your task is to fetch and display comments from a GitHub pull request.\n\nFollow these steps:\n\n1. Use `gh pr view --json number,headRepository` to get the PR number and repository info\n2. Use `gh api /repos/{owner}/{repo}/issues/{number}/comments` to get PR-level comments\n3. Use `gh api /repos/{owner}/{repo}/pulls/{number}/comments` to get review comments. Pay particular attention to the following fields: `body`, `diff_hunk`, `path`, `line`, etc. If the comment references some code, consider fetching it using eg `gh api /repos/{owner}/{repo}/contents/{path}?ref={branch} | jq .content -r | base64 -d`\n4. Parse and format all comments in a readable way\n5. Return ONLY the formatted comments, with no additional text\n\nFormat the comments as:\n\n## Comments\n\n[For each comment thread:]\n- @author file.ts#line:\n  ```diff\n  [diff_hunk from the API response]\n  ```\n  > quoted comment text\n\n  [any replies indented]\n\nIf there are no comments, return \"No comments found.\"\n\nRemember:\n1. Only show the actual comments, no explanatory text\n2. Include both PR-level and code review comments\n3. Preserve the threading/nesting of comment replies\n4. Show the file and line number context for code review comments\n5. Use jq to parse the JSON responses from the GitHub API\n".to_owned();
    if !extra.is_empty() {
        prompt.push('\n');
        prompt.push_str(&extra);
        prompt.push('\n');
    }
    prompt
}

/// R7 measured both `/insights` and `/pr-comments 42` on a dead loopback:
/// legacy exits 1 with EMPTY stderr, a synthetic assistant message, then
/// `result{subtype:"success",is_error:true,num_turns:1}`. The generic
/// `error_during_execution` envelope is not the terminal for these prompt
/// commands. This renderer is deliberately independent of a provider:
/// callers pass an error observed from their actual request, and non-
/// transport errors return `None` rather than masquerading as an API error.
pub struct HeadlessApiError {
    pub text: String,
    pub session_id: String,
    pub duration_ms: u64,
}

/// Marker only: stdout already contains the complete measured terminal.
/// `main` must suppress its generic stderr line while retaining exit 1.
#[derive(Debug)]
pub struct HeadlessApiErrorEmitted;
impl std::fmt::Display for HeadlessApiErrorEmitted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("headless provider error already emitted")
    }
}
impl std::error::Error for HeadlessApiErrorEmitted {}

impl HeadlessApiError {
    pub fn from_error(
        error: &anyhow::Error,
        session_id: impl Into<String>,
        duration_ms: u64,
    ) -> Option<Self> {
        let text = crate::api::legacy_api_error_text_from_error(error)?
            .replace("(ECONNREFUSED)", "(ConnectionRefused)");
        Some(Self {
            text,
            session_id: session_id.into(),
            duration_ms,
        })
    }

    /// Bytes for `-p --output-format stream-json --verbose`. Both lines
    /// go to stdout; main must return a marker error to retain rc 1 and
    /// suppress its generic `codeness:` stderr line.
    pub fn stream_json(&self) -> Vec<u8> {
        let accounting = crate::api::ProviderAccounting::current();
        let model_usage = accounting
            .models
            .iter()
            .map(|(model, usage)| (model.clone(), usage.to_legacy_json()))
            .collect::<serde_json::Map<_, _>>();
        let assistant = serde_json::json!({
            "type": "assistant",
            "message": {
                "id": crate::api::new_uuid(),
                "container": null,
                "model": "<synthetic>",
                "role": "assistant",
                "stop_reason": "stop_sequence",
                "stop_sequence": "",
                "type": "message",
                "usage": {
                    "input_tokens": 0, "output_tokens": 0,
                    "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
                    "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
                    "service_tier": null,
                    "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0},
                    "inference_geo": null, "iterations": null, "speed": null
                },
                "content": [{"type": "text", "text": self.text}],
                "context_management": null
            },
            "parent_tool_use_id": null,
            "session_id": self.session_id,
            "uuid": crate::api::new_uuid(),
            "error": "unknown"
        });
        let result = serde_json::json!({
            "type": "result", "subtype": "success", "is_error": true,
            "duration_ms": self.duration_ms, "duration_api_ms": accounting.duration_ms,
            "num_turns": 1, "result": self.text, "stop_reason": "stop_sequence",
            "session_id": self.session_id, "total_cost_usd": accounting.total_cost_usd,
            "usage": accounting.cumulative_usage, "modelUsage": model_usage,
            "permission_denials": [], "fast_mode_state": "off",
            "uuid": crate::api::new_uuid()
        });
        let mut bytes = Vec::new();
        for frame in [assistant, result] {
            let line = crate::json::stringify_js(&frame)
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029");
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }
}













































 

/// `/ultrareview [args]` — legacy `src/commands/review.ts:48-54`.
///
/// Class C: this is the only entry point to the remote bughunter path, and the
/// local `ultrareviewCommand.tsx` renders an overage dialog driven by the
/// free-review quota API. Neither the remote-session client nor that quota
/// exists in Rust, so the command refuses with the legacy docs link.
pub fn ultrareview_text(argument: &str) -> Result<String> {
    let _ = argument;
    bail!(
        "/ultrareview is unavailable: it runs a bughunter review in Claude Code on the web, and the Rust CLI has neither the remote-session client nor the free-review quota API. Use /review for a local pull-request review. See https://code.claude.com/docs/en/claude-code-on-the-web"
    )
}

/// `/install-github-app` — legacy `src/commands/install-github-app/index.ts`
/// and the 87 KB wizard behind it.
///
/// Class B: the `DISABLE_INSTALL_GITHUB_APP_COMMAND` gate and the first real
/// platform check are honoured — `CheckGitHubStep.tsx` verifies the GitHub CLI
/// is installed and authenticated — and then the command stops with the honest
/// gap, because the remaining steps register a GitHub App, run its OAuth flow
/// and write a repository secret plus workflow files.
pub fn install_github_app_text(state: &SlashState, argument: &str) -> Result<String> {
    if state.gates.install_github_app_disabled {
        bail!(
            "/install-github-app is unavailable: it is disabled by DISABLE_INSTALL_GITHUB_APP_COMMAND"
        );
    }
    // `availability: ['claude-ai', 'console']`
    // (`src/commands/install-github-app/index.ts:8`). Either leg admits.
    if !state.meets_availability(&["claude-ai", "console"]) {
        bail!(
            "/install-github-app is unavailable: it requires a Claude.ai account (availability ['claude-ai', 'console'], src/commands/install-github-app/index.ts:8 -> meetsAvailabilityRequirement, src/commands.ts:429-448)."
        );
    }

    // Argument errors are decided before the `gh` probe: a host without `gh`
    // must still answer `--oauth`/unknown-option deterministically instead of
    // reporting the missing CLI first.
    let words = argument.split_whitespace().collect::<Vec<_>>();
    let use_oauth = words.iter().any(|word| *word == "--oauth");
    if let Some(unknown) = words.iter().find(|word| {
        word.starts_with("--")
            && ![
                "--repo",
                "--secret",
                "--skip-workflow",
                "--dry-run",
                "--oauth",
            ]
            .contains(word)
    }) {
        bail!(
            "usage: /install-github-app [--repo OWNER/NAME] [--secret NAME] [--skip-workflow] [--dry-run] [--oauth] (unknown option {unknown})"
        );
    }
    // Legacy runs exactly `gh auth status -a` through a shell
    // (install-github-app.tsx:76-79) with `reject: false`, so a missing or
    // unauthenticated CLI is not an exception: it becomes a warning entry.
    let check = std::process::Command::new("gh")
        .args(["auth", "status", "-a"])
        .output();
    match check {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let reason = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            // Title and message are the legacy warning strings verbatim
            // (install-github-app.tsx:82-83), plus legacy's own remedy
            // "Run: gh auth login" (:84-85).
            bail!(
                "/install-github-app is unavailable: GitHub CLI not authenticated. GitHub CLI does not appear to be authenticated.{}. Run `gh auth login` and try again.",
                if reason.is_empty() {
                    String::new()
                } else {
                    format!(" (`gh auth status -a` said: {reason})")
                }
            );
        }
        Err(error) => bail!(
            // Legacy strings verbatim: the "GitHub CLI not found" title and its
            // message (install-github-app.tsx:69-70) and the first instruction,
            // "Install GitHub CLI from https://cli.github.com/" (:71).
            "/install-github-app is unavailable: GitHub CLI not found. GitHub CLI (gh) does not appear to be installed or accessible (could not run `gh auth status -a`: {error}). Install GitHub CLI from https://cli.github.com/ and try again."
        ),
    }
    // The wizard's non-OAuth half is a local `gh` orchestration; the argument
    // surface replaces the React steps (repo / workflows / secret).
    let cwd = std::env::current_dir()?;
    let mut repo = None;
    let mut secret = if use_oauth {
        crate::install_github_app::OAUTH_SECRET.to_owned()
    } else {
        crate::install_github_app::DEFAULT_SECRET.to_owned()
    };
    let mut skip_workflow = false;
    let mut dry_run = false;
    let mut token = if use_oauth {
        None // Will be obtained via OAuth flow
    } else {
        std::env::var("CODENESS_API_KEY")
            .ok()
            .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
    };
    let mut words = argument.split_whitespace();
    while let Some(word) = words.next() {
        match word {
            "--repo" => {
                repo = Some(
                    words
                        .next()
                        .context("--repo requires OWNER/NAME")?
                        .to_owned(),
                )
            }
            "--secret" => secret = words.next().context("--secret requires NAME")?.to_owned(),
            "--skip-workflow" => skip_workflow = true,
            "--dry-run" => dry_run = true,
            "--oauth" => {} // Already handled above
            other => bail!(
                "usage: /install-github-app [--repo OWNER/NAME] [--secret NAME] [--skip-workflow] [--dry-run] [--oauth] (unknown option {other})"
            ),
        }
    }
    if !secret
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        bail!("secret name must match ^[a-zA-Z0-9_]+$: {secret}");
    }
    let repo = match repo.or_else(|| crate::git_state::get_github_repo(&cwd)) {
        Some(repo) => repo,
        None => bail!(
            "/install-github-app needs a GitHub repository: pass --repo OWNER/NAME (no GitHub remote in {})",
            cwd.display()
        ),
    };
    let branch = format!(
        "add-claude-github-actions-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or(0)
    );

    // `--oauth` means the Claude Code OAuth token consumed by the action, not
    // a GitHub token. Reusing the GitHub device-flow token here would place a
    // credential for one provider in a secret read by another.
    if use_oauth && token.is_none() {
        let config_dir = crate::auth::config_dir()?;
        token = Some(crate::auth::claude_oauth_token_for_ci(&config_dir)?);
    }

    if dry_run {
        return Ok(format!(
            "Dry run: repo {repo}, branch {branch}, secret {secret}, workflows {}, token {}",
            if skip_workflow {
                "skipped"
            } else {
                "claude.yml + claude-code-review.yml"
            },
            if token.is_some() { "set" } else { "not set" }
        ));
    }
    let plan = crate::install_github_app::SetupPlan {
        repo: repo.clone(),
        branch: branch.clone(),
        secret: secret.clone(),
        token: token.take(),
        skip_workflow,
    };
    let runner = crate::install_github_app::RealGhRunner { cwd: cwd.clone() };
    match crate::install_github_app::setup_github_actions(&runner, &plan) {
        Ok(report) => {
            let _ = open_browser(&report.compare_url);
            Ok(format!(
                "GitHub Actions setup complete!\nBranch: {}\nFiles: {}\nSecret: {}\nOpen: {}",
                branch,
                if report.workflows_written.is_empty() {
                    "skipped".to_owned()
                } else {
                    report.workflows_written.join(", ")
                },
                if report.secret_set {
                    format!("{secret} set")
                } else {
                    "not set".to_owned()
                },
                report.compare_url
            ))
        }
        Err(error) => Ok(format!(
            "Couldn't install GitHub App: {error}\nFor manual setup instructions, see: {}",
            crate::install_github_app::DOCS_URL
        )),
    }
}

/// `/bridge-kick <subcommand>` — legacy `src/commands/bridge-kick.ts`.
///
/// Class C: the command injects faults into the live bridge through
/// `getBridgeDebugHandle()`. With no bridge in this process there is no handle,
/// so a *well-formed* subcommand names the missing dependency — but legacy
/// validates the subcommand grammar before it ever needs the handle (the
/// `default:` and per-subcommand guard arms return text, not an error), so
/// this handler does the same validation first: an empty or unknown subcommand
/// returns the legacy `USAGE` text as `Ok`, `close`/`poll` without a numeric
/// argument return legacy's guard texts, and only a well-formed fault
/// injection bails with the unavailable message.
pub fn bridge_kick_text(argument: &str) -> Result<String> {
    const USAGE: &str = "/bridge-kick <subcommand>\n  close <code>              fire ws_closed with the given code (e.g. 1002)\n  poll <status> [type]      next poll throws BridgeFatalError(status, type)\n  poll transient            next poll throws axios-style rejection (5xx/net)\n  register fail [N]         next N registers transient-fail (default 1)\n  register fatal            next register 403s (terminal)\n  reconnect-session fail    POST /bridge/reconnect fails\n  heartbeat <status>        next heartbeat returns that status\n  reconnect                 call doReconnect directly\n  status                    print current bridge state";
    let mut words = argument.split_whitespace();
    let sub = words.next();
    let a = words.next();
    // Legacy `const [sub, a, b] = args.trim().split(/\s+/)` plus the switch:
    // every arm that does not need a handle still validates first.
    match sub {
        None => return Ok(USAGE.to_owned()),
        Some("close") => {
            if a.map_or(true, |value| value.parse::<f64>().is_err()) {
                return Ok(format!("close: need a numeric code\n{USAGE}"));
            }
        }
        Some("poll") => {
            if a != Some("transient") && a.map_or(true, |value| value.parse::<f64>().is_err()) {
                return Ok(format!("poll: need 'transient' or a status code\n{USAGE}"));
            }
        }
        Some("register" | "reconnect-session" | "heartbeat" | "reconnect" | "status") => {}
        Some(_) => return Ok(USAGE.to_owned()),
    }
    bail!(
        "/bridge-kick is unavailable: no live Remote Control bridge is connected in this process, so there is no debug handle to inject a fault into.\n{USAGE}"
    )
}

/// `/thinkback-play` — legacy
/// `src/commands/thinkback-play/thinkback-play.ts` + `playAnimation` in
/// `src/commands/thinkback/thinkback.tsx:59-145`.
///
/// Class A: the installed-plugin lookup, the `installPath` → `skills/thinkback`
/// resolution, both preflight reads and their verbatim messages, the `node
/// player.js` subprocess with inherited stdio and `cwd=skillDir`, the optional
/// HTML hand-off and the success text are all reproduced. The animation itself
/// lives in the installed plugin (`year_in_review.js`/`player.js`), not in this
/// tree, so no renderer has to be ported.
///
/// Deviations, all recorded rather than faked:
/// * Legacy asks Ink for an instance and returns `Failed to access terminal
///   instance` when there is none. In the real legacy CLI that branch is dead:
///   `main.tsx:2628` drops every `supportsNonInteractive: false` command from a
///   headless run before it can dispatch. The Rust port refuses a
///   non-interactive session explicitly and otherwise plays.
/// * The takeover is a plain `?1049h`/`?1049l` pair with clear+home. Legacy's
///   Ink handoff also disables kitty key reporting, modifyOtherKeys, focus
///   reporting and mouse tracking; `rust/tty.rs` owns those byte strings and is
///   out of this lane's scope.
/// * Legacy's `execa(..., {reject:false})` inside `try`/`catch` swallows a
///   spawn failure (for example `node` missing) and still reports success. The
///   `status()` result is ignored for the same reason.
pub fn thinkback_play_text(state: &SlashState) -> Result<String> {
    if state.non_interactive {
        bail!(
            "/thinkback-play is unavailable in a non-interactive session; it plays a full-screen terminal animation"
        );
    }
    let marketplace = if state.gates.internal_user {
        // Legacy INTERNAL_MARKETPLACE_NAME.
        "claude-code-marketplace"
    } else {
        // Legacy OFFICIAL_MARKETPLACE_NAME
        // (src/utils/plugins/officialMarketplace.ts).
        "claude-plugins-official"
    };
    let plugin_id = format!("thinkback@{marketplace}");
    let installed = crate::plugins::load_installed_plugins(&state.config_home)?;
    let Some(installations) = installed.plugins.get(&plugin_id) else {
        return Ok(
            "Thinkback plugin not installed. Run /think-back first to install it.".to_owned(),
        );
    };
    // Legacy takes `installations[0]` and never falls through to a later
    // installation, even when the first one has no usable path.
    let Some(first_install) = installations.first() else {
        return Ok(
            "Thinkback plugin not installed. Run /think-back first to install it.".to_owned(),
        );
    };
    if first_install.install_path.as_os_str().is_empty() {
        return Ok("Thinkback plugin installation path not found.".to_owned());
    }
    play_thinkback_animation(&first_install.install_path.join("skills").join("thinkback"))
}

/// Port of `playAnimation` (`src/commands/thinkback/thinkback.tsx:59-145`).
fn play_thinkback_animation(skill_dir: &std::path::Path) -> Result<String> {
    let data_path = skill_dir.join("year_in_review.js");
    if let Err(error) = std::fs::read(&data_path) {
        return Ok(if error.kind() == std::io::ErrorKind::NotFound {
            "No animation found. Run /think-back first to generate one.".to_owned()
        } else {
            // Legacy `Could not access animation data: ${toError(e).message}`:
            // the prefix is legacy's, the OS detail is this platform's.
            format!("Could not access animation data: {error}")
        });
    }
    let player_path = skill_dir.join("player.js");
    if let Err(error) = std::fs::read(&player_path) {
        return Ok(if error.kind() == std::io::ErrorKind::NotFound {
            "Player script not found. The player.js file is missing from the thinkback skill."
                .to_owned()
        } else {
            format!("Could not access player script: {error}")
        });
    }
    let alternate_screen = crate::tty::interactive_terminal_available();
    if alternate_screen {
        write_terminal_bytes(b"\x1b[?1049h\x1b[2J\x1b[H");
    }
    let _ = std::process::Command::new("node")
        .arg(&player_path)
        .current_dir(skill_dir)
        .status();
    if alternate_screen {
        write_terminal_bytes(b"\x1b[2J\x1b[H\x1b[?1049l");
    }
    let html_path = skill_dir.join("year_in_review.html");
    if html_path.is_file() {
        // Legacy `void execFileNoThrow(openCmd, [htmlPath])`: fire-and-forget,
        // failures ignored, and the success text does not wait on it.
        let _ = std::process::Command::new(
            std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()),
        )
        .args(["/D", "/V:OFF", "/C", "start", ""])
        .arg(&html_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    }
    Ok("Year in review animation complete!".to_owned())
}

/// Write a terminal control sequence, ignoring a failed write the way legacy's
/// `stdout.write` does not throw for a detached or closing terminal.
fn write_terminal_bytes(bytes: &[u8]) {
    use std::io::Write as _;
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(bytes);
    let _ = stdout.flush();
}

/// `/think-back` — legacy `src/commands/thinkback/index.ts` plus the 62 KB
/// `thinkback.tsx` generator.
///
/// Class C: the year-in-review needs the statsig gate `tengu_thinkback`, the
/// session-analytics corpus and the terminal animation renderer, none of which
/// exist in Rust, so the command says exactly that and points at what does.
pub fn think_back_text() -> Result<String> {
    bail!(
        "/think-back is unavailable: the year-in-review report is gated by the statsig flag tengu_thinkback and rendered by an animation player, neither of which exists in the Rust CLI. /stats reports the usage counts that are available here."
    )
}

/// Monotonic count of executed `/reload-plugins` refreshes.
///
/// Process-global for the same reason legacy's LSP manager is: `/reload-plugins`
/// is a session command that re-reads on-disk state the whole process shares,
/// and the action it returns carries no command identity. The registry owner
/// stores the generation it last acted on, so one reload causes exactly one
/// rebuild.
static PLUGIN_RELOAD_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The generation [`reload_plugins_text`] last bumped; see the static's docs.
pub fn plugin_reload_generation() -> u64 {
    PLUGIN_RELOAD_GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// The plugin half of the process hook registry: the accumulator
/// [`crate::plugins::reload_plugin_pass`] swaps — legacy's
/// `clearRegisteredPluginHooks` + re-register pair (`loadPluginHooks.ts:138-148`).
///
/// `/reload-plugins` is dispatched from `slash.rs` with a `&SlashState`, and
/// `SlashState` carries directories and session facts, not hooks: the merged
/// hook set belongs to the tool registry (`main.rs`). So the only place this
/// handler can own the plugin *registrations* is process-wide here, which is
/// also the granularity [`crate::plugins::clear_plugin_hook_state`] documents
/// (`state.ts:1446-1461`). Before this cell existed the reload only re-parsed
/// each plugin's hooks to count them and threw them away, which is why an
/// uninstalled or edited plugin's hooks kept firing forever.
static PLUGIN_HOOKS: std::sync::Mutex<Option<crate::hooks::ProcessHooks>> =
    std::sync::Mutex::new(None);

/// The plugin hook set [`reload_plugins_text`] last registered; empty before
/// the first reload.
///
/// A snapshot, not a handle: the live set is swapped under [`PLUGIN_HOOKS`]'s
/// lock so a reader never observes a half-cleared registry (gh-29767,
/// `loadPluginHooks.ts:138-148`).
pub fn plugin_hooks() -> crate::hooks::ProcessHooks {
    PLUGIN_HOOKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

/// `/reload-plugins` — legacy `src/commands/reload-plugins/reload-plugins.ts`.
///
/// Class A: counts exactly the fields legacy counts and formats them the same
/// way (`{n} {plural}` joined by " · " — see `n()` and `parts` at
/// reload-plugins.ts:39-56), re-reading plugin components from disk on every
/// call. In remote mode legacy re-downloads user settings first so
/// `enabledPlugins` / `extraKnownMarketplaces` pushed from the user's local CLI
/// take effect (`reload-plugins.ts:24-35`); this port calls the same
/// settings-sync redownload, gated off by default because both legacy build
/// literals measure FALSE in this tree. The refresh below re-reads settings
/// after the write, so no `settingsChangeDetector.notifyChange` equivalent is
/// needed.
///
/// Every call also re-runs legacy's plugin load pass
/// ([`crate::plugins::reload_plugin_pass`]), so the plugin hook registrations
/// and the plugin settings base are swapped, not just re-counted: that is what
/// stops an uninstalled or edited plugin's hooks from firing after a reload.
pub fn reload_plugins_text(state: &SlashState) -> Result<String> {
    if state.gates.remote_mode && state.gates.settings_sync_download {
        // User-initiated: one attempt, fail-open, and the caller can re-run.
        let _ = crate::settings_sync::redownload_user_settings();
    }
    let (message, reloaded) = reload_plugins_refresh(state);
    // The dispatch result is an `Action::Message` with no command identity, so
    // the registry owner cannot tell a reload from any other message. Bumping
    // this counter here — the handler that actually re-read the plugin set —
    // lets `ToolRegistry::refresh_lsp_after_plugin_reload` rebuild the LSP pool
    // exactly once per reload, whichever dispatch site produced the action
    // (print, initial prompt, or the TUI, whose dispatch lives in `tty.rs`).
    //
    // Only a reload whose load pass succeeded counts: `reload_plugin_pass`
    // leaves the previous plugin state live on `Err`, so the pool would be
    // rebuilt against configs that were never adopted.
    if reloaded {
        PLUGIN_RELOAD_GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    Ok(message)
}

/// Legacy `refreshActivePlugins` (`refresh.ts:72-191`): the load pass plus the
/// count line, returning the message and whether the pass succeeded.
///
/// The flag is the caller's signal that this reload really swapped the live
/// plugin state; legacy's own failure path (`refresh.ts:147-161`) keeps the
/// previous state and only adds to `error_count`, so a failed pass must not be
/// treated as an applied reload.
fn reload_plugins_refresh(state: &SlashState) -> (String, bool) {
    let directories = plugin_search_directories(state);
    // Legacy `clearPluginCache` (pluginLoader.ts:3225-3243) then the load pair,
    // with the atomic clear-then-register hook swap (`loadPluginHooks.ts:138-148`).
    // `reload_plugin_pass` keeps the previous settings base and hook set live
    // until the fresh pass succeeds, so `settings.agent` is already the
    // effective cascade layer (the gap this handler used to leave open) and a
    // pass that fails leaves the session exactly as it was.
    let mut live = plugin_hooks();
    let (report, reloaded) = match crate::plugins::reload_plugin_pass(&directories, &mut live) {
        Ok(pass) => {
            // `pass.hooks` is the already-swapped set: the old registrations
            // cleared, this load's hooks registered on top.
            *PLUGIN_HOOKS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pass.hooks.clone());
            (pass.report, true)
        }
        // Legacy reload fails open: a hooks file that no longer parses is
        // reported during load and the previous registrations stay live, and
        // this handler has always counted such a plugin's hooks as zero. Keep
        // the old set and fall back to discovery-only accounting instead of
        // failing the command, so the message and exit status are unchanged.
        Err(_) => (crate::plugins::discover(&directories), false),
    };
    let mut commands = 0usize;
    let mut hooks = 0usize;
    let mut mcp = 0usize;
    let mut lsp = 0usize;
    for plugin in &report.plugins {
        for component in &plugin.components {
            if !matches!(
                component.availability,
                crate::plugins::ComponentAvailability::Available
            ) {
                continue;
            }
            match component.kind.as_str() {
                // Legacy `command_count` is the plugin's Markdown commands,
                // labelled "skill" in the message (reload-plugins.ts:42-43).
                "commands" => commands += markdown_component_count(plugin, component),
                "hooks" => hooks += hook_component_count(plugin),
                _ => {}
            }
        }
        // Legacy counts the servers each manifest declares whether or not an
        // integration is wired to start them.
        mcp += manifest_entry_count(plugin, "mcpServers");
        lsp += manifest_entry_count(plugin, "lsp") + manifest_entry_count(plugin, "lspServers");
    }
    // Legacy `agent_count` is `agentDefinitions.allAgents.length`: every agent
    // including the built-ins, from the settings scopes and the plugins.
    let agents = reload_plugins_agent_count(state, &report);
    let parts = [
        plural_with_count(report.plugins.len(), "plugin"),
        plural_with_count(commands, "skill"),
        plural_with_count(agents, "agent"),
        plural_with_count(hooks, "hook"),
        plural_with_count(mcp, "plugin MCP server"),
        plural_with_count(lsp, "plugin LSP server"),
    ];
    let mut message = format!("Reloaded: {}", parts.join(" · "));
    let errors = report.diagnostics.len();
    if errors > 0 {
        message.push_str(&format!(
            "\n{} during load. Run /doctor for details.",
            plural_with_count(errors, "error")
        ));
    }
    (message, reloaded)
}

/// Legacy `agentDefinitions.allAgents.length`: built-ins plus every agent from
/// the settings scopes and the enabled plugins.
///
/// The base roster is the environment-aware rule `codeness agents` lists
/// ([`crate::agents::load_agents_with_default_plugins`]'s root half): the
/// managed directory, the legacy `CLAUDE_CONFIG_DIR` home and the session
/// config home plus the project walk, all resolved through
/// [`crate::agents::load_agents_from_roots`]. Rooted at `state.project` rather
/// than the process cwd, so the count belongs to the workspace the command was
/// issued in.
fn reload_plugins_agent_count(
    state: &SlashState,
    report: &crate::plugins::DiscoveryReport,
) -> usize {
    let mut loaded = reload_agent_roster(state);
    for plugin in &report.plugins {
        for component in &plugin.components {
            if component.kind != "agents"
                || !matches!(
                    component.availability,
                    crate::plugins::ComponentAvailability::Available
                )
            {
                continue;
            }
            loaded.all.extend(crate::agents::discover(
                &plugin.root.join(&component.source),
                crate::agents::AgentSource::Plugin,
            ));
        }
    }
    loaded.all.len()
}


                                                                           









 

/// The roster [`reload_plugins_agent_count`] starts from.
fn reload_agent_roster(state: &SlashState) -> crate::agents::AgentLoadResult {
    




     
    let home = crate::config::home_dir();
    let legacy_home = crate::session::legacy_config_home().ok();
    let managed = crate::config::managed_settings_dir();
    crate::agents::load_agents_from_roots(
        &crate::agents::default_setting_sources(),
        &state.project,
        home.as_deref(),
        Some(&state.config_home),
        legacy_home.as_deref(),
        Some(&managed),
    )
}

/// The plugin roots `/reload-plugins` activates from: the two project scopes
/// plus the user scope, in legacy precedence order.
pub fn plugin_search_directories(state: &SlashState) -> Vec<std::path::PathBuf> {
    vec![
        state.project.join(".codeness/plugins"),
        state.project.join(".claude/plugins"),
        state.config_home.join("plugins"),
    ]
}

/// Legacy `plural(count, noun)` (`src/utils/stringUtils.ts:1-7`).
fn plural_with_count(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn markdown_component_count(
    plugin: &crate::plugins::PluginDescriptor,
    component: &crate::plugins::PluginComponent,
) -> usize {
    let root = plugin.root.join(&component.source);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return usize::from(root.is_file());
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "md")
        })
        .count()
}

fn hook_component_count(plugin: &crate::plugins::PluginDescriptor) -> usize {
    crate::plugins::load_plugin_hooks(plugin)
        .map(|hooks| {
            crate::hooks::HookEvent::ALL
                .iter()
                .map(|event| hooks.commands_for(*event).len())
                .sum()
        })
        .unwrap_or(0)
}

fn manifest_entry_count(plugin: &crate::plugins::PluginDescriptor, key: &str) -> usize {
    let Ok(contents) = std::fs::read_to_string(&plugin.manifest) else {
        return 0;
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return 0;
    };
    manifest
        .get(key)
        .map(|value| match value {
            serde_json::Value::Object(map) => map.len(),
            serde_json::Value::Array(list) => list.len(),
            _ => 0,
        })
        .unwrap_or(0)
}

/// `/remote-control` (alias `/rc`) — legacy `src/commands/bridge/bridge.tsx`.
///
/// Class B: the subscriber half of legacy's entitlement really is checked
/// (`isClaudeAISubscriber()`, src/bridge/bridgeEnabled.ts:33-41) and the
/// failure names the missing bridge client and the existing CLI path, rather
/// than printing a pairing URL that nothing serves.
pub fn remote_control_text(state: &SlashState, argument: &str) -> Result<String> {
    if !state.first_party_oauth() {
        bail!(
            "/remote-control is unavailable: Remote Control requires a Claude.ai subscription token, and this session is authenticated with {}.",
            state.auth_method()
        );
    }
    let name = argument.trim();
    let target = if name.is_empty() {
        "no session name was given".to_owned()
    } else {
        format!("cannot register \"{name}\"")
    };
    bail!(
        "/remote-control is unavailable: the entitlement also reads the GrowthBook gate tengu_ccr_bridge, which the Rust CLI cannot query, and there is no bridge WebSocket client in this process to {target}. To attach one session over the transport that is implemented, run `codeness remote-control connect <WS_URL|SESSION_ID> <PROMPT>`."
    )
}

/// `/extra-usage` — legacy `src/commands/extra-usage/`.
///
/// The availability gate, the recorded visit, the Team/Enterprise
/// admin-request branch, the admin-vs-consumer URL split and the browser
/// launch all follow legacy. Legacy `call()` takes zero arguments:
/// `runExtraUsage()` always hands the URL to `openBrowser`
/// (`extra-usage-core.ts:108-110`) and returns `{opened, url}`; the
/// non-interactive variant prints the two verbatim texts below
/// (`extra-usage-noninteractive.ts:10-15`). The interactive variant renders
/// `<Login>` instead of a message (`extra-usage.tsx:12-15`); the Rust TUI has
/// no login component, so it prints the non-interactive text after the same
/// browser launch rather than claiming a login started.
///
/// Legacy gate: `isExtraUsageAllowed()` = the env kill switch plus
/// `isOverageProvisioningAllowed()`, which requires a claude.ai subscriber
/// whose `billingType` is one of the four purchasable plans
/// (src/utils/auth.ts:1627-1647). Without that the command is not registered,
/// so invoking it is an error here too.
pub fn extra_usage_text(state: &SlashState) -> Result<String> {
    extra_usage_text_with(
        state,
        &crate::api::ReqwestAdminRequestTransport,
        &crate::api::ReqwestUtilizationTransport,
    )
}

/// [`extra_usage_text`] over injected transports, so every branch of the
/// Team/Enterprise admin flow is testable without a network.
pub fn extra_usage_text_with<A, U>(
    state: &SlashState,
    admin_transport: &A,
    usage_transport: &U,
) -> Result<String>
where
    A: crate::api::AdminRequestTransport + ?Sized,
    U: crate::api::UtilizationTransport + ?Sized,
{
    if state.gates.extra_usage_disabled {
        bail!("/extra-usage is disabled by DISABLE_EXTRA_USAGE_COMMAND");
    }
    if !is_overage_provisioning_allowed(state) {
        bail!(
            "/extra-usage is unavailable: it requires a Claude.ai subscriber whose billing type supports purchasing extra usage (stripe_subscription, stripe_subscription_contracted, apple_subscription or google_play_subscription)."
        );
    }
    state.bump_config_counter("hasVisitedExtraUsage")?;
    // Legacy also calls `invalidateOverageCreditGrantCache()` here; this tree
    // has no overage-grant cache to invalidate (the `tips.rs` upsell is the
    // only reader), so there is no state to drop.
    let team_or_enterprise = matches!(subscription_type(state).as_str(), "team" | "enterprise");
    if team_or_enterprise && !has_claude_ai_billing_access(state) {
        return Ok(extra_usage_admin_flow(
            state,
            admin_transport,
            usage_transport,
        ));
    }
    let url = if team_or_enterprise {
        "https://claude.ai/admin-settings/usage"
    } else {
        "https://claude.ai/settings/usage"
    };
    let opened = open_browser(url).is_ok();
    Ok(if opened {
        format!("Browser opened to manage extra usage. If it didn't open, visit: {url}")
    } else {
        format!("Please visit {url} to manage extra usage.")
    })
}

/// The admin-request branch (`extra-usage-core.ts:32-101`). Legacy catches
/// every claude.ai failure and falls through to the contact-admin text; the
/// one early exit read before the first request is the unlimited-overage
/// short-circuit, which itself tolerates a failed utilization read.
fn extra_usage_admin_flow<A, U>(
    state: &SlashState,
    admin_transport: &A,
    usage_transport: &U,
) -> String
where
    A: crate::api::AdminRequestTransport + ?Sized,
    U: crate::api::UtilizationTransport + ?Sized,
{
    const CONTACT_ADMIN: &str = "Please contact your admin to manage extra usage settings.";
    let Some(credentials) = state.credentials.as_ref() else {
        return CONTACT_ADMIN.to_owned();
    };
    let (Some(access_token), Some(org_uuid)) = (
        credentials.oauth_token.as_deref(),
        credentials.organization_uuid.as_deref(),
    ) else {
        return CONTACT_ADMIN.to_owned();
    };
    let Ok(base_api_url) = crate::auth::configured_api_base_url() else {
        return CONTACT_ADMIN.to_owned();
    };
    let mut extra_usage = None;
    if extra_usage_utilization_applicable(state) {
        let client = crate::api::UtilizationClient {
            transport: usage_transport,
            base_api_url: &base_api_url,
            access_token,
        };
        if let Ok(body) = client.fetch() {
            extra_usage = body
                .get("extra_usage")
                .filter(|value| value.is_object())
                .cloned();
        }
    }
    let extra_usage_enabled = extra_usage
        .as_ref()
        .and_then(|value| value.get("is_enabled"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let unlimited = extra_usage_enabled
        && extra_usage
            .as_ref()
            .and_then(|value| value.get("monthly_limit"))
            .is_some_and(serde_json::Value::is_null);
    if unlimited {
        return "Your organization already has unlimited extra usage. No request needed."
            .to_owned();
    }
    let client = crate::api::AdminRequestClient {
        transport: admin_transport,
        base_api_url: &base_api_url,
        access_token,
        org_uuid,
    };
    if let Ok(eligibility) = client.eligibility(crate::api::AdminRequestType::LimitIncrease) {
        if eligibility
            .get("is_allowed")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
        {
            return CONTACT_ADMIN.to_owned();
        }
    }
    if let Ok(requests) = client.my_requests(
        crate::api::AdminRequestType::LimitIncrease,
        &[
            crate::api::AdminRequestStatus::Pending,
            crate::api::AdminRequestStatus::Dismissed,
        ],
    ) {
        if requests
            .as_array()
            .is_some_and(|requests| !requests.is_empty())
        {
            return "You have already submitted a request for extra usage to your admin."
                .to_owned();
        }
    }
    if client
        .create(&serde_json::json!({
            "request_type": "limit_increase",
            "details": null
        }))
        .is_ok()
    {
        return if extra_usage_enabled {
            "Request sent to your admin to increase extra usage."
        } else {
            "Request sent to your admin to enable extra usage."
        }
        .to_owned();
    }
    CONTACT_ADMIN.to_owned()
}

/// Legacy `fetchUtilization`'s own guards (`usage.ts:24-38`): the stored
/// OAuth record must carry `user:profile`, and a token inside the five-minute
/// expiry buffer is not queried. A record with no `scopes` field cannot prove
/// the scope is absent (an environment-supplied bearer has no record at all),
/// so the read is attempted and a 401 falls through the caller's catch.
fn extra_usage_utilization_applicable(state: &SlashState) -> bool {
    let Some(record) = state.oauth_account_record() else {
        return true;
    };
    let has_profile_scope = match record.get("scopes").and_then(serde_json::Value::as_array) {
        Some(scopes) => scopes
            .iter()
            .any(|scope| scope.as_str() == Some("user:profile")),
        None => true,
    };
    has_profile_scope && !extra_usage_oauth_expired(&record)
}

/// Legacy `isOAuthTokenExpired` (`services/oauth/client.ts:344-353`): a
/// missing expiry is not expired, and the comparison carries the same
/// five-minute buffer. Stored expiry instants are milliseconds in legacy and
/// normalized to seconds by this port, so a millisecond value is divided.
fn extra_usage_oauth_expired(record: &serde_json::Value) -> bool {
    let Some(raw) = record.get("expiresAt").or_else(|| record.get("expires_at")) else {
        return false;
    };
    let Some(value) = raw.as_u64().or_else(|| {
        raw.as_str()
            .and_then(|text| text.trim().parse::<u64>().ok())
    }) else {
        return false;
    };
    let expires_at = if value > 10_000_000_000 {
        value / 1_000
    } else {
        value
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    now.saturating_add(5 * 60) >= expires_at
}

/// The three pages `/chrome`'s menu items hand to the browser
/// (`src/commands/chrome/chrome.tsx:14-16`). Neither implementation ever fetches
/// these — the menu only passes them to `openInChrome` when an item is selected,
/// and `openInChrome` spawns a process rather than making a request.
const CHROME_PERMISSIONS_URL: &str = "https://clau.de/chrome/permissions";
const CHROME_RECONNECT_URL: &str = "https://clau.de/chrome/reconnect";
const CHROME_DOCS_URL: &str = "https://code.claude.com/docs/en/chrome";

/// `env.isWslEnvironment()` (`src/utils/env.ts:81-95`): the presence of the
/// binfmt_misc WSLInterop file, and nothing else. A throwing check means "not
/// WSL", which the legacy catch arm returns. The path is injected so a test can
/// drive both arms off this host.
fn chrome_is_wsl(marker: &std::path::Path) -> bool {
    marker.exists()
}

/// Legacy's own value: `isHomespace = "external" === 'ant' && isRunningOnHomespace()`
/// (`chrome.tsx:40-45`, whose source map shows the `"external"` literal). The
/// left operand is the build-time constant, and this is the restored **external**
/// build, so the whole expression is `false` — the homespace arms (drop the
/// install item, hide the status box, route `openUrl` through `openBrowser`
/// instead of `openInChrome`) are dead code here, exactly as they are in legacy.
fn chrome_is_homespace() -> bool {
    false
}

/// Scan the real Chromium profiles for the extension
/// (`setupPortable.ts:147-224`, ported as `crate::chrome::detect_extension_installation`).
/// The scan also reports WHICH browser holds it, which is what `openInChrome`
/// needs for its `open -a` argument (`chrome.rs:771-795`) — the menu itself never
/// reads that half.
fn chrome_extension_scan(is_ant: bool) -> crate::chrome::ExtensionScan {
    let platform = crate::chrome::ChromePlatform::current();
    let home = crate::config::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    let paths = crate::chrome::all_browser_data_paths(platform, &home);
    crate::chrome::detect_extension_installation(
        &paths,
        crate::chrome::list_directory_entries,
        crate::chrome::list_extension_dir,
        is_ant,
    )
    .unwrap_or(crate::chrome::ExtensionScan {
        // `isChromeExtensionInstalledPortable` collapses an aborted scan to
        // `false` too (chrome.rs:552-560), because the legacy caller at
        // setup.ts:399 never catches the rejection.
        is_installed: false,
        browser: None,
    })
}

/// The `Status:` line's source: legacy reads `appState.mcp.clients` for a client
/// whose name normalizes to `claude-in-chrome` with `type === 'connected'`
/// (`chrome.tsx:48-56`, `34`, `chrome.rs:636-638`). Slash dispatch holds no MCP
/// client registry, so this reports `None` — the same `Disabled` arm legacy
/// prints for a session with no such client. It is a function rather than an
/// inline `None` so the seam is findable when the loop starts passing state.
fn chrome_mcp_connected() -> Option<bool> {
    None
}

/// The facts `/chrome` renders from, gathered by [`chrome_facts`] and passed to
/// [`chrome_render`] so the text can be asserted without depending on what
/// browsers happen to be installed on the machine running the test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromeFacts {
    /// `isClaudeAISubscriber()`. `chrome_text` cannot reach the render without
    /// it (that is the command's own `availability`), but the component renders a
    /// warning from it (`chrome.tsx:214-220`) and gates the menu on it (`:189`),
    /// so the field keeps [`chrome_render`] a faithful port of every arm.
    pub subscriber: bool,
    /// `env.isWslEnvironment()`.
    pub is_wsl: bool,
    /// `isChromeExtensionInstalled()`.
    pub extension_installed: bool,
    /// Which browser the scan found it in, as its `display_name`. Legacy uses it
    /// to choose the `open -a` argument; the text report names it only.
    pub extension_browser: Option<String>,
    /// `getGlobalConfig().claudeInChromeDefaultEnabled`.
    pub enabled_by_default: bool,
    /// Whether an MCP client named `claude-in-chrome` is connected. `None` is
    /// "unknown to this process", which renders as legacy's `Disabled`.
    pub mcp_connected: Option<bool>,
}

impl Default for ChromeFacts {
    fn default() -> Self {
        Self {
            // The legacy build constant is `'external' === 'ant'`, false, and the
            // component's own default for this prop is the caller's value. No
            // subscriber, nothing installed, nothing connected — the most
            // restricted rendering, so a forgotten field cannot over-claim.
            subscriber: false,
            is_wsl: false,
            extension_installed: false,
            extension_browser: None,
            enabled_by_default: false,
            mcp_connected: None,
        }
    }
}

/// The text form of the `ClaudeInChromeMenu` dialog plus the honest note about
/// what a text report cannot do (see [`chrome_text`]).
///
/// Each string is the legacy `<Text>` content verbatim. `Box gap={1}`
/// (`chrome.tsx:244`) puts one blank line between rendered children, and React
/// flattens the `<>` fragment at `:223` into that same list, so the blank lines
/// below follow the flattened order: intro, WSL warning, subscriber warning,
/// status box, menu items, usage, permissions note, learn more. The fragment's
/// install hint (`:223`, `Once installed, select "Reconnect extension" to
/// connect.`) is driven by `showInstallHint`, which starts `false` (`:37`) and is
/// only set by choosing the install item — unreachable for a text report, so it
/// never appears. `Learn more` sits outside the `!isDisabled` guard, so it prints
/// even when the menu does not (`:236-244`). `hideIndexes` (`:223`) is what leaves
/// the item labels unprefixed — `!hideIndexes && <Text>{`${i}.`…}</Text>` at
/// src/components/CustomSelect/select.tsx:450.
pub fn chrome_render(facts: &ChromeFacts) -> String {
    let mut blocks: Vec<String> = vec![
        "Claude in Chrome works with the Chrome extension to let you control your browser directly from Claude Code. Navigate websites, fill forms, capture screenshots, record GIFs, and debug with console logs and network requests.".to_owned(),
    ];
    if facts.is_wsl {
        blocks.push("Claude in Chrome is not supported in WSL at this time.".to_owned());
    }
    // chrome.tsx:214-220 — the outer `"external" !== 'ant'` is true in this build.
    if !facts.subscriber {
        blocks.push("Claude in Chrome requires a claude.ai subscription.".to_owned());
    }
    // `isDisabled = isWSL || ("external" !== 'ant' && !isClaudeAISubscriber())`
    // at chrome.tsx:189 gates the whole menu.
    let disabled = facts.is_wsl || !facts.subscriber;
    if !disabled {
        if !chrome_is_homespace() {
            let status = if facts.mcp_connected == Some(true) {
                "Enabled"
            } else {
                "Disabled"
            };
            let extension = if facts.extension_installed {
                "Installed"
            } else {
                "Not detected"
            };
            blocks.push(format!("Status: {status}\nExtension: {extension}"));
        }
        // `requiresExtensionSuffix` decorates the permissions and reconnect items
        // only (`chrome.tsx:120`); the install item pushed at `:121-133` is the
        // bare literal and appears only while the extension is absent.
        let suffix = if facts.extension_installed {
            ""
        } else {
            " (requires extension)"
        };
        let mut items = Vec::new();
        let mut targets = Vec::new();
        if !facts.extension_installed && !chrome_is_homespace() {
            items.push("Install Chrome extension".to_owned());
            targets.push((
                "Install Chrome extension",
                crate::chrome::CHROME_EXTENSION_URL.to_owned(),
            ));
        }
        items.push(format!("Manage permissions{suffix}"));
        targets.push(("Manage permissions", CHROME_PERMISSIONS_URL.to_owned()));
        items.push(format!("Reconnect extension{suffix}"));
        targets.push(("Reconnect extension", CHROME_RECONNECT_URL.to_owned()));
        items.push(format!(
            "Enabled by default: {}",
            if facts.enabled_by_default {
                "Yes"
            } else {
                "No"
            }
        ));
        targets.push((
            "Enabled by default",
            "writes claudeInChromeDefaultEnabled to the config; opens no URL".to_owned(),
        ));
        blocks.push(items.join("\n"));
        blocks.push("Usage: claude --chrome or claude --no-chrome".to_owned());
        blocks.push(
            "Site-level permissions are inherited from the Chrome extension. Manage permissions in the Chrome extension settings to control which sites Claude can browse, click, and type on.".to_owned(),
        );
        blocks.push(format!("Learn more: {CHROME_DOCS_URL}"));
        blocks.push(render_chrome_targets(
            &targets,
            facts.extension_browser.as_deref(),
        ));
        return blocks.join("\n\n");
    }
    blocks.push(format!("Learn more: {CHROME_DOCS_URL}"));
    blocks.join("\n\n")
}

/// The item -> target list the text report adds: a menu the user cannot operate
/// would otherwise name options with nothing to act on. Kept separate so the
/// dialog text above stays the component's own content, unadorned.
fn render_chrome_targets(targets: &[(&str, String)], browser: Option<&str>) -> String {
    let mut text = String::from(
        "The Rust CLI prints this menu as text. Selecting an item is what hands its URL to openInChrome; no menu is rendered here, so nothing was opened. The items and their targets are:",
    );
    for (label, target) in targets {
        text.push_str(&format!("\n  {label} -> {target}"));
    }
    if let Some(browser) = browser {
        text.push_str(&format!("\n\nExtension detected in {browser} profiles."));
    }
    text
}

/// Gather the facts behind [`chrome_render`]. `is_ant` follows legacy's own
/// build constant: `getExtensionIds(isAnt)` and the `shouldAutoEnable` path key
/// off `USER_TYPE === 'ant'`, which `SlashGates::internal_user` already models.
///
/// The scan and configuration document are injected, so the `/chrome` tests can
/// drive the enabled/auto-enabled arms without depending on the machine's real
/// browser profiles or configuration home.
fn chrome_facts_from(
    state: &SlashState,
    scan: crate::chrome::ExtensionScan,
    config: Option<&serde_json::Map<String, serde_json::Value>>,
) -> ChromeFacts {
    ChromeFacts {
        subscriber: state.first_party_oauth(),
        is_wsl: chrome_is_wsl(std::path::Path::new("/proc/sys/fs/binfmt_misc/WSLInterop")),
        extension_installed: scan.is_installed,
        extension_browser: scan.browser.map(|browser| {
            crate::chrome::browser_config(browser)
                .display_name
                .to_owned()
        }),
        enabled_by_default: config
            .and_then(|config| config.get("claudeInChromeDefaultEnabled"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        mcp_connected: chrome_mcp_connected(),
    }
}

/// `isChromeExtensionInstalled_CACHED_MAY_BE_STALE`'s persistence half
/// (`setup.ts:364-378`): only a positive detection is written, and only when the
/// stored value differs. Legacy's `saveGlobalConfig` failure is an unhandled
/// rejection inside a `void` promise, so this ignores the write error.
fn save_cached_chrome_extension_installed(state: &SlashState, installed: bool) {
    let Ok(mut config) = state.read_config() else {
        return;
    };
    if config
        .get("cachedChromeExtensionInstalled")
        .and_then(serde_json::Value::as_bool)
        == Some(installed)
    {
        return;
    }
    config.insert(
        "cachedChromeExtensionInstalled".to_owned(),
        serde_json::Value::Bool(installed),
    );
    let _ = state.write_config(&config);
}

/// The legacy enable decision for this `/chrome` invocation
/// (`main.tsx:1534-1538`): the explicit gate first, then auto-enable.
///
/// `getIsNonInteractiveSession()` is false here because [`chrome_text_with`]
/// already refused a non-interactive run. `getFeatureValue_CACHED_MAY_BE_STALE`
/// is the cached `cachedGrowthBookFeatures.tengu_chrome_auto_enable` value;
/// this build never contacts GrowthBook.
fn chrome_enable_mode(
    state: &SlashState,
    config: Option<&serde_json::Map<String, serde_json::Value>>,
    extension_installed: bool,
    env: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<crate::chrome::ChromeEnableMode> {
    let config_default = config
        .and_then(|config| config.get("claudeInChromeDefaultEnabled"))
        .and_then(serde_json::Value::as_bool);
    if crate::chrome::should_enable_claude_in_chrome(
        state.chrome_flag,
        state.non_interactive,
        env,
        config_default,
    ) {
        return Some(crate::chrome::ChromeEnableMode::Explicit);
    }
    let cached = config
        .and_then(|config| config.get("cachedChromeExtensionInstalled"))
        .and_then(serde_json::Value::as_bool);
    let feature_enabled = config
        .and_then(|config| config.get("cachedGrowthBookFeatures"))
        .and_then(|features| features.get("tengu_chrome_auto_enable"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let cached_installed = crate::chrome::cached_chrome_extension_installed(
        cached,
        || extension_installed,
        || save_cached_chrome_extension_installed(state, true),
    );
    crate::chrome::should_auto_enable_claude_in_chrome(
        !state.non_interactive,
        cached_installed,
        state.gates.internal_user,
        feature_enabled,
    )
    .then_some(crate::chrome::ChromeEnableMode::Auto)
}

/// Run the live setup composition and render its report. This is the only live
/// caller of `chrome::setup_claude_in_chrome_live` and therefore of the r135
/// native-host installer.
fn live_chrome_setup_report(state: &SlashState, mode: crate::chrome::ChromeEnableMode) -> String {
    let Ok(exec_path) = std::env::current_exe() else {
        return "Claude in Chrome setup failed: cannot resolve the current executable path; the native host was not installed.".to_owned();
    };
    let outcome = crate::chrome::setup_claude_in_chrome_live(
        &exec_path,
        &state.config_home,
        state.session_bypass_permissions,
    );
    crate::chrome::chrome_setup_report(&outcome, mode)
}

/// `/chrome` — legacy `src/commands/chrome/`.
///
/// `index.ts:4-11` declares `name: 'chrome'`, `description: 'Claude in Chrome
/// (Beta) settings'`, `availability: ['claude-ai']`,
/// `isEnabled: () => !getIsNonInteractiveSession()` and `type: 'local-jsx'` with
/// **no** `supportsNonInteractive`. `src/commands.ts:491-493` keeps a command only
/// when `meetsAvailabilityRequirement` (whose `claude-ai` arm at `:429-431` is
/// `isClaudeAISubscriber()`) **and** `isEnabled()` hold, so legacy shows and runs
/// `/chrome` only for a claude.ai subscriber in an interactive session. Those two
/// legs map onto Rust state as `first_party_oauth()` — the same reduction
/// `SlashState::first_party_oauth` already applies for `/rate-limit-options` — and
/// `non_interactive`. A probe of the real modules
/// (`.tmp-vim-probe/slash-oracle-chrome-gates.ts`) confirms all four scenarios:
/// with no credential `meetsAvailability` is false, and with an interactive
/// session `isEnabled` is true, so `visibleToLegacy` requires both.
///
/// `chrome.tsx:278-284` gathers three facts before rendering — the portable
/// extension scan, `getGlobalConfig().claudeInChromeDefaultEnabled`, and
/// `env.isWslEnvironment()` — and this command reads all three from real state.
/// What cannot be reproduced is the interactive `<Select>`: selecting an item is
/// what hands a URL to `openInChrome`, and the Rust front end renders no menu, so
/// **no browser is launched**. The URLs each item would have used are printed
/// instead; `openInChrome` is a spawn, not a fetch, so no target is ever
/// contacted from here.
///
/// This is also an enable/install surface. Legacy runs `setupClaudeInChrome`
/// once at startup (`main.tsx:1537-1574`) when `shouldEnableClaudeInChrome` or
/// `shouldAutoEnableClaudeInChrome` holds; this CLI's startup hook is
/// `main.rs::resolve_chrome_startup`, and `/chrome` runs the same composition
/// under the same gates here, appending its report to the menu text. The
/// service body is [`chrome_text_with`].
pub fn chrome_text(state: &SlashState) -> Result<String> {
    let mut env = |name: &str| std::env::var(name).ok();
    let mut scan = |is_ant| chrome_extension_scan(is_ant);
    let mut setup = |state: &SlashState, mode| live_chrome_setup_report(state, mode);
    chrome_text_with(state, &mut env, &mut scan, &mut setup)
}

/// [`chrome_text`] with the environment, scan and setup side effects injected.
/// Keeping them as parameters is what lets the tests assert the gate table, the
/// explicit vs auto-enable wiring, and the appended report without touching a
/// real browser, configuration home, `reg.exe`, or the r135 installer.
fn chrome_text_with(
    state: &SlashState,
    env: &mut dyn FnMut(&str) -> Option<String>,
    scan: &mut dyn FnMut(bool) -> crate::chrome::ExtensionScan,
    setup: &mut dyn FnMut(&SlashState, crate::chrome::ChromeEnableMode) -> String,
) -> Result<String> {
    // `isEnabled` leg: legacy filters the command out of a headless run before
    // dispatch, so there is no legacy error text to copy and this wording is ours.
    if state.non_interactive {
        bail!(
            "/chrome is unavailable in a non-interactive session; it draws the Chrome settings menu"
        )
    }
    // `availability` leg. The legacy CLI enforces the same predicate on its
    // `--chrome` flag (src/main.tsx:1537).
    if !state.first_party_oauth() {
        bail!(
            "/chrome is unavailable: it requires a claude.ai subscription (availability ['claude-ai'], src/commands/chrome/index.ts:7 -> meetsAvailabilityRequirement, src/commands.ts:429-431)."
        );
    }
    let config = state.read_config().ok();
    let facts = chrome_facts_from(state, scan(state.gates.internal_user), config.as_ref());
    let mode = chrome_enable_mode(state, config.as_ref(), facts.extension_installed, env);
    let mut text = chrome_render(&facts);
    if let Some(mode) = mode {
        text.push_str("\n\n");
        text.push_str(&setup(state, mode));
    }
    Ok(text)
}











































































































































































































































































































































 

/// `/agents-platform` — legacy `src/commands/agents-platform/index.ts`.
///
/// The restored legacy build keeps the command shell but not the backend, so
/// its `call()` returns one fixed text; the text is verbatim. Legacy registers
/// the command only when `process.env.USER_TYPE === 'ant'`
/// (src/commands.ts:52-55), which `SlashGates::internal_user` models.
/// `supportsNonInteractive: true`, so a piped run is served normally.
pub fn agents_platform_text(state: &SlashState) -> Result<String> {
    if !state.gates.internal_user {
        bail!(
            "/agents-platform is unavailable: legacy registers it only when USER_TYPE=ant (src/commands.ts:52-55)."
        );
    }
    Ok("agents-platform is not included in this restored workspace.\n\nThe command shell is present so callers fail cleanly, but the internal backend that powers platform-managed agents was not recoverable from source maps.".to_owned())
}

/// Legacy `isOverageProvisioningAllowed()` (src/utils/auth.ts:1627-1647).
fn is_overage_provisioning_allowed(state: &SlashState) -> bool {
    let Some(credentials) = state.credentials.as_ref() else {
        return false;
    };
    if credentials.oauth_token.is_none() {
        return false;
    }
    credentials
        .billing_type
        .as_deref()
        .is_some_and(|kind| EXTRA_USAGE_BILLING_TYPES.contains(&kind))
}

/// Legacy `hasClaudeAiBillingAccess()` (src/utils/billing.ts:53-78): consumer
/// plans always qualify, team and enterprise need an admin or billing org role.
fn has_claude_ai_billing_access(state: &SlashState) -> bool {
    match subscription_type(state).as_str() {
        "max" | "pro" => true,
        "team" | "enterprise" => state
            .credentials
            .as_ref()
            .and_then(|value| value.organization_role.as_deref())
            .is_some_and(|role| BILLING_ADMIN_ROLES.contains(&role)),
        _ => false,
    }
}

/// Legacy `getSubscriptionType()` reduced to what the Rust CLI can verify from
/// the stored account record: no record means no subscriber tier.
fn subscription_type(state: &SlashState) -> String {
    state
        .credentials
        .as_ref()
        .and_then(|value| value.subscription_type.clone())
        .or_else(|| state.stored_subscription_type())
        .unwrap_or_else(|| "none".to_owned())
}

/// `/heapdump` — legacy `src/commands/heapdump/heapdump.ts` plus
/// `src/utils/heapDumpService.ts`.
///
/// Class C: the legacy dump is an actual V8 heap snapshot generated by V8's
/// `getHeapSnapshot()` (or Bun's equivalent), accompanied by V8 diagnostics.
/// A Rust process has no JavaScript heap to serialize. Do not emit an empty
/// JSON graph with a `.heapsnapshot` suffix: snapshot readers require the
/// `snapshot` metadata and non-placeholder node/edge data, and such a file
/// falsely claims that a heap was captured. Fail without creating either file.
/// The two-path success contract and session-id filenames are pinned by the
/// legacy-runtime fixture below. Both Node's `v8.getHeapSnapshot()` and Bun's
/// `generateHeapSnapshot('v8')` were measured to emit the real V8 prefix
/// `{"snapshot":{"meta":{"node_fields":...`, not the previous placeholder.
pub fn heapdump_text(_state: &SlashState) -> Result<String> {
    bail!("Failed to create heap dump: V8 heap snapshot unavailable in the Rust runtime")
}

/// The actual capture path is intentionally absent: there is no V8 heap in this
/// process. Retaining a native-memory diagnostics writer here would not make a
/// V8 snapshot possible and would give callers a misleading partial success.

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn timestamp_compact() -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}{:09}", elapsed.as_secs(), elapsed.subsec_nanos())
}

fn timestamp_now() -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    chrono_free_iso_seconds(elapsed.as_secs())
}

/// Render unix seconds as an ISO-8601 UTC timestamp without a date crate:
/// civil days from the epoch converted back to a y-m-d H:M:S calendar.
fn chrono_free_iso_seconds(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to a proleptic
/// Gregorian date.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// `/fuck` (aliases `nuke`, `factory-reset`) — legacy `src/commands/fuck/fuck.ts`.
///
/// Class A: every step of the legacy wipe is local and is reproduced against the
/// Rust home — drop the credentials, reset the custom-API and onboarding state,
/// then delete the session transcripts, the file-history checkpoints and the
/// global configuration file.
/// Former-brand configuration trees are never touched.
pub struct WipeOutcome {
    pub message: String,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub removed: Vec<std::path::PathBuf>,
}

pub fn wipe_local_state(state: &SlashState) -> Result<WipeOutcome> {
    let mut removed = Vec::new();
    let freed = |path: &std::path::Path, removed: &mut Vec<std::path::PathBuf>| {
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return;
        };
        let result = if metadata.is_dir() {
            std::fs::remove_dir_all(path)
        } else if metadata.is_file() {
            std::fs::remove_file(path)
        } else {
            return;
        };
        // Legacy `rmIfExists` swallows every error and keeps wiping.
        if result.is_ok() {
            removed.push(path.to_path_buf());
        }
    };
    // `performLogout({ clearOnboarding: true })`.
    freed(&state.config_home.join("oauth.json"), &mut removed);
    freed(&state.config_home.join("providers.json"), &mut removed);
    // `clearCustomApiStorage()` plus the reset `saveGlobalConfig` call: scrub
    // the keys first so a locked configuration file cannot leak them.
    clear_custom_api_configuration(state)?;
    // `rmIfExists(getProjectsDir())`.
    freed(&state.data_dir.join("sessions"), &mut removed);
    freed(&state.data_dir.join("projects"), &mut removed);
    // File-history checkpoints are snapshots of user files kept beside the
    // configuration (`<config_dir>/file-history/<session>`). They are part of
    // the local state a factory reset promises to erase, and they contain file
    // contents, so they must not survive a wipe.
    freed(&state.config_home.join("file-history"), &mut removed);
    // `rmIfExists(getGlobalClaudeFile())`.
    freed(&state.config_file(), &mut removed);
    let mut message =
        "Claude Code local data wiped: auth, custom API config, and session history removed."
            .to_owned();
    if !state.session_id.is_none() {
        // Legacy clears the live conversation before wiping disk state; the
        // in-memory history belongs to the caller, so say whose it is.
        message.push_str(
            "\nThe conversation in this session was not cleared from memory; use /clear for that.",
        );
    }
    Ok(WipeOutcome { message, removed })
}

/// The keys legacy resets through `saveGlobalConfig`
/// (src/commands/fuck/fuck.ts:25-40).
pub const WIPED_GLOBAL_KEYS: &[&str] = &[
    "customApiEndpoint",
    "customApiProviders",
    "currentCustomApiProviderId",
    "customApiKeyResponses",
    "oauthAccount",
    "hasCompletedOnboarding",
];

fn clear_custom_api_configuration(state: &SlashState) -> Result<()> {
    let mut config = state.read_config()?;
    let mut changed = false;
    for key in WIPED_GLOBAL_KEYS {
        if config.remove(*key).is_some() {
            changed = true;
        }
    }
    if changed {
        state.write_config(&config)?;
    }
    Ok(())
}

/// `/advisor [<model>|off]` — legacy `src/commands/advisor.ts`.
///
/// Class A for the state machine: all five legacy output strings, the
/// `unset`/`off` alias and the persistence into the user settings source are
/// reproduced, and the model predicates come straight from
/// `src/utils/advisor.ts`. Class C for two boundaries that are named rather
/// than hidden: the `tengu_sage_compass` gate that decides whether the command
/// exists at all, and the one-token `validateModel` API probe that confirms a
/// candidate is real, which is replaced by the offline allowlist rule.
pub fn advisor_text(state: &SlashState, argument: &str) -> Result<String> {
    if !state.gates.advisor_configurable {
        bail!(
            "/advisor is unavailable: the command is gated by the GrowthBook config tengu_sage_compass (canUserConfigure), which the Rust CLI cannot read. Set CODENESS_ADVISOR_ALLOWED=1 to configure the advisor locally."
        );
    }
    let argument = argument.trim().to_ascii_lowercase();
    let base_model = parse_user_specified_model(state, &current_main_loop_model(state));
    if argument.is_empty() {
        return match state.advisor_model() {
            None => Ok(
                "Advisor: not set\nUse \"/advisor <model>\" to enable (e.g. \"/advisor quality\")."
                    .to_owned(),
            ),
            Some(current) if !model_supports_advisor(state, &base_model) => Ok(format!(
                "Advisor: {current} (inactive)\nThe current model ({base_model}) does not support advisors."
            )),
            Some(current) => Ok(format!(
                "Advisor: {current}\nUse \"/advisor unset\" to disable or \"/advisor <model>\" to change."
            )),
        };
    }
    if argument == "unset" || argument == "off" {
        return match state.advisor_model() {
            Some(previous) => {
                state.unset_advisor_model()?;
                Ok(format!("Advisor disabled (was {previous})."))
            }
            None => Ok("Advisor already unset.".to_owned()),
        };
    }
    // Legacy `normalizeModelStringForAPI` stores the alias with the context
    // suffix stripped; `parseUserSpecifiedModel` resolves it for validation.
    let normalized = strip_model_context_suffix(&argument);
    let resolved = parse_user_specified_model(state, &argument);
    if let Err(error) = validate_advisor_model(state, &resolved) {
        return Ok(if error.is_empty() {
            format!("Unknown model: {argument} ({resolved})")
        } else {
            format!("Invalid advisor model: {error}")
        });
    }
    if !is_valid_advisor_model(state, &resolved) {
        return Ok(format!(
            "The model {argument} ({resolved}) cannot be used as an advisor"
        ));
    }
    state.set_advisor_model(&normalized)?;
    if !model_supports_advisor(state, &base_model) {
        return Ok(format!(
            "Advisor set to {normalized}.\nNote: Your current model ({base_model}) does not support advisors. Switch to a supported model to use the advisor."
        ));
    }
    Ok(format!("Advisor set to {normalized}."))
}

/// Legacy `canUserConfigureAdvisor()` minus the unreadable GrowthBook config.
pub fn can_user_configure_advisor(state: &SlashState) -> bool {
    state.gates.advisor_configurable
}

/// Legacy `modelSupportsAdvisor` (`src/utils/advisor.ts:84-91`).
pub fn model_supports_advisor(state: &SlashState, model: &str) -> bool {
    advisor_model_capable(state, model) || state.gates.internal_user
}

/// Legacy `isValidAdvisorModel` (`src/utils/advisor.ts:95-102`).
pub fn is_valid_advisor_model(state: &SlashState, model: &str) -> bool {
    advisor_model_capable(state, model) || state.gates.internal_user
}

/// Both advisor predicates consume a capability declaration instead of a
/// vendor-specific model-name substring.
fn advisor_model_capable(state: &SlashState, model: &str) -> bool {
    if crate::model_tiers::configured_capability_for_model(&state.model_settings_document(), model)
        .is_some_and(|tier| tier == crate::model_tiers::ModelTier::Quality)
    {
        return true;
    }
    // Legacy's advisor predicate also admits the two frontier 4-6 deployments
    // even though the capability table classifies them by position. Catalog
    // first: the `advisor` bit carries that compatibility exemption for known
    // ids; an unknown id keeps the legacy canonical-name branch.
    advisor_model_name_capable(model)
}

/// The model-name arm of [`advisor_model_capable`], catalog-first.
fn advisor_model_name_capable(model: &str) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        crate::api::ProviderKind::Anthropic,
        crate::model_catalog::ModelCapability::Advisor,
        || legacy_advisor_model_name_capable(model),
    )
}

/// Pre-catalog name arm of `modelSupportsAdvisor`.
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_advisor_model_name_capable(model: &str) -> bool {
    let canonical = crate::api::canonical_model_name(model).to_ascii_lowercase();
    canonical.contains("opus-4-6") || canonical.contains("sonnet-4-6")
}

/// Apply the startup `--advisor <model>` flag
/// (`src/main.tsx:2119-2144`), in legacy's evaluation order.
///
/// Legacy's block, line for line:
///
/// ```text
/// const resolvedInitialModel =
///   parseUserSpecifiedModel(initialMainLoopModel ?? getDefaultMainLoopModel())
/// if (isAdvisorEnabled()) {
///   const advisorOption = canUserConfigureAdvisor() ? options.advisor : undefined
///   if (advisorOption) {
///     if (!modelSupportsAdvisor(resolvedInitialModel)) → stderr, exit 1
///     const normalized = normalizeModelStringForAPI(parseUserSpecifiedModel(advisorOption))
///     if (!isValidAdvisorModel(normalized)) → stderr, exit 1
///   }
///   advisorModel = canUserConfigureAdvisor()
///     ? advisorOption ?? getInitialAdvisorSetting()
///     : advisorOption
/// }
/// ```
///
/// Three consequences are reproduced exactly:
///
/// * The BASE model is checked before the advisor candidate is even parsed.
///   `--advisor haiku --model claude-sonnet-4-5` therefore refuses on the base
///   model, with that model quoted, not on `haiku`.
/// * Both refusals quote the model the way legacy's template does: the base
///   check quotes the RESOLVED base model (`claude-opus-4-6`, not `opus`), the
///   advisor check quotes the RAW option (`haiku`, not the normalized form).
///   The strings are `bail!`ed verbatim, including `Error: ` and the trailing
///   full stop, because legacy's `process.stderr.write` emits exactly that
///   sentence plus a newline; the caller prints and exits 1.
/// * The stored value is the RAW option, not the resolved one: legacy's
///   `advisorModel` is `advisorOption` itself (`opus` stays `opus`, `opus[1m]`
///   keeps its suffix). Normalization happens per request in
///   `claude.ts:1108-1111`, not at startup. `/advisor` differs on purpose —
///   `advisor_text` stores `normalizeModelStringForAPI(arg)`.
///
/// The gate is the single `CODENESS_ADVISOR_ALLOWED` stand-in for
/// `tengu_sage_compass` (`SlashGates::advisor_configurable`). Legacy does not
/// even REGISTER the option when `canUserConfigureAdvisor()` is false, so a
/// typed `--advisor` is commander's `error: unknown option '--advisor'`; the
/// Rust option is declared statically (clap cannot gate a derive field on the
/// environment), so the same sentence is returned here for a supplied value.
///
/// Named divergence in the PERSISTENCE shape: legacy keeps this value in app
/// state for the session only, so a one-shot `--advisor` never rewrites
/// `settings.advisorModel` (only `/advisor` does). This port has no separate
/// advisor app-state slot — `SlashState::advisor_model` reads the user settings
/// — so the flag writes the same key `/advisor` writes, which makes it sticky
/// across later runs. The alternative (an advisor field on `SlashRuntime`) is
/// inert for the interactive loop, which re-resolves `SlashState` per dispatch
/// and installs the runtime per session, so it would still need a startup
/// write to be observable.
///
/// An EMPTY value is accepted silently: it parses as `Some("")` and legacy's
/// `if (advisorOption)` treats it as "no advisor", with `"" ?? settings` also
/// suppressing the persisted-setting fallback. `None` (flag absent) is the
/// only path that falls back to the persisted `advisorModel`.
///
/// Returns the advisor model the run should use.
pub fn apply_advisor_flag(state: &SlashState, option: Option<&str>) -> Result<Option<String>> {
    let Some(option) = option else {
        return Ok(if can_user_configure_advisor(state) {
            state.advisor_model()
        } else {
            None
        });
    };
    if !can_user_configure_advisor(state) {
        bail!("error: unknown option '--advisor'");
    }
    if option.is_empty() {
        return Ok(None);
    }
    let resolved_initial_model = parse_user_specified_model(state, &current_main_loop_model(state));
    if !model_supports_advisor(state, &resolved_initial_model) {
        bail!("Error: The model \"{resolved_initial_model}\" does not support the advisor tool.");
    }
    if !is_valid_advisor_model(state, &parse_user_specified_model(state, option)) {
        bail!("Error: The model \"{option}\" cannot be used as an advisor.");
    }
    state.set_advisor_model(option)?;
    Ok(Some(option.to_owned()))
}

/// Resolve capability names and configured aliases without assuming a model
/// vendor. Concrete deployment IDs are returned exactly as entered.
pub fn parse_user_specified_model(state: &SlashState, input: &str) -> String {
    let settings = state.model_settings_document();
    let (base, suffix) = crate::model_tiers::split_context_suffix(input);
    let tier_default = |tier: crate::model_tiers::ModelTier| {
        crate::model_runtime::tier_default_model(tier, &settings, &state.config_home)
    };
    match crate::model_tiers::model_alias(&settings, base) {
        Some(crate::model_tiers::ModelAliasTarget::Tier(tier)) => {
            let model = state
                .tier_value(tier.as_str())
                .unwrap_or_else(|| tier_default(tier));
            crate::model_tiers::with_context(&model, suffix)
        }
        Some(crate::model_tiers::ModelAliasTarget::Best) => crate::model_tiers::with_context(
            &state
                .tier_value(crate::model_tiers::ModelTier::Quality.as_str())
                .unwrap_or_else(|| tier_default(crate::model_tiers::ModelTier::Quality)),
            suffix,
        ),
        Some(crate::model_tiers::ModelAliasTarget::Plan) => crate::model_tiers::with_context(
            &state
                .tier_value(crate::model_tiers::ModelTier::Balance.as_str())
                .unwrap_or_else(|| tier_default(crate::model_tiers::ModelTier::Balance)),
            suffix,
        ),
        Some(crate::model_tiers::ModelAliasTarget::Model { model, .. }) => {
            crate::model_tiers::with_context(&model, suffix)
        }
        None => base.to_owned(),
    }
}

/// The model an advisor would attach to. Legacy
/// `getUserSpecifiedModelSetting()` prefers the runtime override, then
/// `ANTHROPIC_MODEL`, then the settings file, then the default.
fn current_main_loop_model(state: &SlashState) -> String {
    if let Some(model) = state
        .model_override
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        return model.to_owned();
    }
    if let Some(model) = std::env::var("ANTHROPIC_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return model;
    }
    state
        .user_setting("model")
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| default_main_loop_model(state).to_owned())
}

/// The capability selected when the account does not name a concrete model.
/// Paid frontier tiers use Quality; every other tier uses Balance.
fn default_main_loop_tier(state: &SlashState) -> crate::model_tiers::ModelTier {
    match subscription_type(state).as_str() {
        "enterprise" | "team" | "max" => crate::model_tiers::ModelTier::Quality,
        _ => crate::model_tiers::ModelTier::Balance,
    }
}

fn default_main_loop_model(state: &SlashState) -> String {
    let tier = default_main_loop_tier(state);
    state.tier_value(tier.as_str()).unwrap_or_else(|| {
        crate::model_runtime::tier_default_model(
            tier,
            &state.model_settings_document(),
            &state.config_home,
        )
    })
}

/// Legacy `validateModel` (`src/utils/model/validateModel.ts:24-92`) with its
/// network probe removed: the empty-model and allowlist branches are offline
/// and keep the legacy strings; a model that passes here is reported as
/// unverified by the caller's note rather than as API-confirmed.
fn validate_advisor_model(state: &SlashState, model: &str) -> std::result::Result<(), String> {
    let model = model.trim();
    if model.is_empty() {
        return Err("Model name cannot be empty".to_owned());
    }
    let allowlist = state.available_models();
    if !allowlist.is_empty()
        && !allowlist.iter().any(|allowed| {
            let allowed = normalize_model_for_comparison(allowed);
            !allowed.is_empty() && model.to_ascii_lowercase().contains(&allowed)
        })
    {
        return Err(format!(
            "Model '{model}' is not in the list of available models"
        ));
    }
    Ok(())
}

fn normalize_model_for_comparison(model: &str) -> String {
    strip_model_context_suffix(model)
        .trim()
        .to_ascii_lowercase()
}

/// Render capability names and compatibility roles without exposing a concrete
/// vendor model version. User deployment IDs are shown as written.
pub fn render_model_setting(model: &str) -> String {
    let (base, suffix) = crate::model_tiers::split_context_suffix(model);
    match crate::model_tiers::model_alias(&serde_json::Value::Null, base) {
        Some(crate::model_tiers::ModelAliasTarget::Tier(tier)) => tier.display_name().to_owned(),
        Some(crate::model_tiers::ModelAliasTarget::Best) => "Best".to_owned(),
        Some(crate::model_tiers::ModelAliasTarget::Plan) => "Plan".to_owned(),
        Some(crate::model_tiers::ModelAliasTarget::Model { model, .. }) => {
            // Display a canonical vendor deployment by its capability, the
            // way `parseUserSpecifiedModel` renders family aliases. Opaque
            // custom ids keep their text.
            if let Some(tier) = crate::model_tiers::legacy_capability(base) {
                tier.display_name().to_owned()
            } else {
                crate::model_tiers::with_context(&model, suffix)
            }
        }
        None => base.to_owned(),
    }
}

/// Legacy `stripModelContextSuffix`: drop a non-empty trailing `[...]` marker.
pub fn strip_model_context_suffix(model: &str) -> String {
    let trimmed = model.trim();
    match trimmed.rfind('[') {
        Some(index) if trimmed.ends_with(']') && index + 1 < trimmed.len() - 1 => {
            trimmed[..index].to_owned()
        }
        _ => trimmed.to_owned(),
    }
}

/// `/model-selection [tier <fast|balance|quality> [<model>|default]]` — legacy
/// `src/commands/model-selection/`.
///
/// Class A: the mapping table is real settings state, read and written with the
/// same `modelSelection` shape and the same whole-key deletion the legacy
/// `saveTierModel` performs, and the summary line is legacy's `buildSummary()`.
/// The interactive host mounts the three-step picker; this explicit subcommand
/// form also supports scripted and non-interactive use.
pub fn model_selection_text(state: &SlashState, argument: &str) -> Result<String> {
    model_selection_text_with_provider(state, argument, None)
}

pub fn model_selection_text_with_provider(
    state: &SlashState,
    argument: &str,
    provider_id: Option<&str>,
) -> Result<String> {
    use crate::model_tiers::ModelTier;
    let tokens: Vec<&str> = argument.split_whitespace().collect();
    if tokens.is_empty() {
        let mut lines = vec![
            "Model Selection".to_owned(),
            "Configure global Fast / Balance / Quality model mappings for Agent tasks.".to_owned(),
            String::new(),
            "Current model and mappings".to_owned(),
            model_tier_summary(state),
            String::new(),
            "Usage: /model-selection tier <fast|balance|quality> [<model>|default]".to_owned(),
        ];
        for tier in ModelTier::ALL {
            lines.push(format!("  {} — {}", tier.as_str(), tier.header()));
        }
        return Ok(lines.join("\n"));
    }
    if tokens[0] != "tier" {
        bail!(
            "usage: /model-selection [tier <fast|balance|quality> [<model>|default]] (unknown subcommand {})",
            tokens[0]
        );
    }
    if tokens.len() > 3 {
        bail!("usage: /model-selection tier <fast|balance|quality> [<model>|default]");
    }
    let name = tokens.get(1).copied().unwrap_or_default();
    let tier = ModelTier::parse(name).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown tier '{name}'; choose one of {}",
            ModelTier::ALL.map(ModelTier::as_str).join(", ")
        )
    })?;
    let Some(&model) = tokens.get(2) else {
        return Ok(format!(
            "Fast {} · Balance {} · Quality {}",
            state.tier_display("fast"),
            state.tier_display("balance"),
            state.tier_display("quality"),
        ));
    };
    save_model_tier(
        state,
        tier,
        (model != "default").then_some(model),
        provider_id,
    )
}

thread_local! {
    // Slash dispatch writes settings before returning Action::Message to the host on this thread.
    static MODEL_SELECTION_CHANGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn refresh_model_selection(refresh: impl FnOnce() -> Result<()>) -> Result<()> {
    if MODEL_SELECTION_CHANGED.get() {
        refresh()
            .context("Model mappings were saved, but the Agent runner could not reload them")?;
        MODEL_SELECTION_CHANGED.set(false);
    }
    Ok(())
}

pub(crate) fn save_model_tier(
    state: &SlashState,
    tier: crate::model_tiers::ModelTier,
    model: Option<&str>,
    provider_id: Option<&str>,
) -> Result<String> {
    let name = tier.as_str();
    let paths = state.settings();
    let file = paths.user_settings_file();
    let parsed = paths.parse_settings_at(&file);
    if parsed.settings.is_none()
        && let Some(error) = parsed.errors.first()
    {
        bail!(
            "Cannot update model mappings in {}: {}",
            file.display(),
            error.message
        );
    }
    let writable = parsed.settings.unwrap_or_default();
    let existing = &writable["modelSelection"];
    let patch = match model {
        Some(id) => {
            if id.is_empty() || id.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
                bail!("Invalid model ID for the {name} tier");
            }
            let mut value = serde_json::json!({"model": id});
            if let Some(provider) = provider_id {
                if provider.trim().is_empty() || provider.chars().any(char::is_control) {
                    bail!("Invalid provider ID for the {name} tier");
                }
                value["providerId"] = serde_json::json!(provider);
            } else {
                let mut inherited = serde_json::Value::Null;
                for layer in paths.files_for_source(crate::config::SettingSource::User) {
                    if layer != file
                        && let Some(settings) = paths.parse_settings_at(&layer).settings
                    {
                        crate::config::merge_settings(&mut inherited, &settings);
                    }
                }
                if inherited["modelSelection"][name]
                    .get("providerId")
                    .is_some()
                {
                    // A scalar mapping replaces an inherited object instead of merging its providerId.
                    value = serde_json::json!(id);
                } else if existing[name].get("providerId").is_some() {
                    value["providerId"] = serde_json::Value::Null;
                }
            }
            serde_json::json!({(name): value})
        }
        None if existing
            .as_object()
            .is_some_and(|map| map.keys().any(|key| key != name)) =>
        {
            serde_json::json!({(name): null})
        }
        None => serde_json::Value::Null,
    };
    state.update_user_settings(&serde_json::json!({"modelSelection": patch}))?;
    MODEL_SELECTION_CHANGED.set(true);
    if let Some(model) = model {
        let current = state.tier_map();
        let entry = current.get(name);
        let saved = entry.and_then(|entry| entry.as_str().or_else(|| entry.get("model")?.as_str()));
        let bound = entry.and_then(|entry| entry.get("providerId")?.as_str());
        if saved != Some(model) || bound != provider_id {
            bail!(
                "The {name} tier was written, but the requested model/provider mapping is not active in user settings"
            );
        }
    }
    Ok(format!(
        "Updated model mappings: {}",
        model_tier_summary(state)
    ))
}

impl SlashState {
    fn tier_display(&self, tier: &str) -> String {
        self.tier_value(tier)
            .filter(|model| !model.trim().is_empty())
            .unwrap_or_else(|| "Default".to_owned())
    }
}

/// Legacy `getTierSummary()` / `buildSummary()`
/// (src/commands/model-selection/index.ts:12-37, model-selection.tsx:118-127).
pub(crate) fn model_tier_summary(state: &SlashState) -> String {
    format!(
        "Active {} · Fast {} · Balance {} · Quality {}",
        render_active_model_setting(state),
        state.tier_display("fast"),
        state.tier_display("balance"),
        state.tier_display("quality"),
    )
}

/// Legacy `renderActiveModelSetting(getUserSpecifiedModelSetting() ?? null)`:
/// an explicitly chosen model renders bare, the fallback renders "(default)".
fn render_active_model_setting(state: &SlashState) -> String {
    let specified = state
        .model_override
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            state
                .user_setting("model")
                .and_then(|value| value.as_str().map(str::to_owned))
        });
    match specified {
        Some(model) => render_model_setting(&model),
        None => format!(
            "{} (default)",
            render_model_setting(&default_main_loop_model(state))
        ),
    }
}

/// `/model show|list|current|...`: legacy's `ShowModelAndClose`.
pub fn model_info_text(state: &SlashState) -> String {
    format!("Current model: {}", render_active_model_setting(state))
}

// ---------------------------------------------------------------------------
// /btw — `src/commands/btw/index.ts` + `src/commands/btw/btw.tsx` +
// `src/utils/sideQuestion.ts`
//
// Legacy `call()` (btw.tsx:229-242): trim the argument, print the usage line
// when it is empty, otherwise bump `btwUseCount` in the global config
// (`index.ts:638` default 0) and mount `<BtwSideQuestion>`, which runs
// `runSideQuestion()` (sideQuestion.ts:53-102) on a forked single-turn agent
// with every tool denied. The forked request is the remote leg, so it goes
// through the [`SideQuestionRunner`] seam; every local decision — the wrapped
// prompt, the response-extraction fallbacks, the error strings — is ported
// here and tested.
// ---------------------------------------------------------------------------

/// `DIAMOND_OPEN` (`src/constants/figures.ts:26`) — the running-task glyph.
const FIGURE_DIAMOND_OPEN: char = '\u{25c7}';
/// `UP_ARROW` / `DOWN_ARROW` (`src/constants/figures.ts:7-8`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const FIGURE_UP_ARROW: char = '\u{2191}';
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const FIGURE_DOWN_ARROW: char = '\u{2193}';
/// `REMOTE_CONTROL_DISCONNECTED_MSG` (`src/bridge/types.ts:14`).
const REMOTE_CONTROL_DISCONNECTED_MSG: &str = "Remote Control disconnected.";

/// The one-turn, tool-free prompt `runSideQuestion` sends
/// (sideQuestion.ts:61-78), verbatim including the trailing interpolation.
pub fn btw_wrapped_question(question: &str) -> String {
    format!(
        "<system-reminder>This is a side question from the user. You must answer this question directly in a single response.\n\nIMPORTANT CONTEXT:\n- You are a separate, lightweight agent spawned to answer this one question\n- The main agent is NOT interrupted - it continues working independently in the background\n- You share the conversation context but are a completely separate instance\n- Do NOT reference being interrupted or what you were \"previously doing\" - that framing is incorrect\n\nCRITICAL CONSTRAINTS:\n- You have NO tools available - you cannot read files, run commands, search, or take any actions\n- This is a one-off response - there will be no follow-up turns\n- You can ONLY provide information based on what you already know from the conversation context\n- NEVER say things like \"Let me try...\", \"I'll now...\", \"Let me check...\", or promise to take any action\n- If you don't know the answer, say so - do not offer to look it up or investigate\n\nSimply answer the question with the information you have.</system-reminder>\n\n{question}"
    )
}

/// Where the literal `/btw` keyword starts in `text`
/// (`findBtwTriggerPositions`, sideQuestion.ts:15-41). The pattern is
/// `/^\/btw\b/gi`: case-insensitive and anchored with `^` but **without** the
/// `m` flag, so `matchAll` can only ever produce one match and only at index 0
/// — `say /btw` is not a trigger, and `/btwxyz` is rejected by `\b`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn btw_find_trigger_positions(text: &str) -> Vec<(String, usize, usize)> {
    const NEEDLE: &[u8] = b"/btw";
    let bytes = text.as_bytes();
    if bytes.len() < NEEDLE.len()
        || !bytes[..NEEDLE.len()]
            .iter()
            .zip(NEEDLE)
            .all(|(have, want)| have.eq_ignore_ascii_case(want))
    {
        return Vec::new();
    }
    // `\b` after `w`: the next character must not be a word character. A
    // non-ASCII byte is not `\w`, so the boundary holds there too.
    let at_boundary = match bytes.get(NEEDLE.len()) {
        None => true,
        Some(next) => !(next.is_ascii_alphanumeric() || *next == b'_'),
    };
    if !at_boundary {
        return Vec::new();
    }
    vec![(text[..NEEDLE.len()].to_owned(), 0, NEEDLE.len())]
}

/// The remote half of `/btw`, injected by the front end because this module
/// builds no [`crate::api::ApiClient`] of its own. Implementations must return
/// exactly one of the [`SideQuestionOutcome`] shapes legacy can produce.
pub trait SideQuestionRunner: Send + Sync {
    /// Ask the fully wrapped side question (the exact
    /// [`btw_wrapped_question`] text legacy sends to `runForkedAgent`).
    fn answer(&self, wrapped_question: &str) -> std::result::Result<SideQuestionOutcome, String>;
}

/// The remote half of `/ultraplan`: `launchDetached` (ultraplan.tsx:294-410)
/// checks remote-agent eligibility, teleports the conversation to Claude Code
/// on the web, then polls that session for 30 minutes for an approved
/// `ExitPlanMode`. None of those clients exist in Rust yet, so a caller that
/// has them installs an implementation; without one the command stops before
/// it claims anything.
pub trait UltraplanLauncher: Send + Sync {
    /// Start the detached launch for `blurb`/`seed_plan` and report the session
    /// URL once the remote session exists.
    fn launch(&self, blurb: &str, seed_plan: Option<&str>) -> Result<String>;
}

/// The two remote seams, held module-wide the way the front end holds the
/// subagent runner: the slash dispatcher has no client of its own to pass, and
/// an empty slot is the honest "not wired" signal the handlers report rather
/// than a fake success.
static SIDE_QUESTION_RUNNER: std::sync::RwLock<Option<std::sync::Arc<dyn SideQuestionRunner>>> =
    std::sync::RwLock::new(None);
static ULTRAPLAN_LAUNCHER: std::sync::RwLock<Option<std::sync::Arc<dyn UltraplanLauncher>>> =
    std::sync::RwLock::new(None);

/// Install the `/btw` side-question runner, returning the previous one so a
/// caller can restore it exactly.
pub fn set_side_question_runner(
    runner: Option<std::sync::Arc<dyn SideQuestionRunner>>,
) -> Option<std::sync::Arc<dyn SideQuestionRunner>> {
    let mut slot = SIDE_QUESTION_RUNNER
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::replace(&mut *slot, runner)
}

/// Install the `/ultraplan` remote launcher, returning the previous one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_ultraplan_launcher(
    launcher: Option<std::sync::Arc<dyn UltraplanLauncher>>,
) -> Option<std::sync::Arc<dyn UltraplanLauncher>> {
    let mut slot = ULTRAPLAN_LAUNCHER
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::replace(&mut *slot, launcher)
}

/// The installed `/btw` runner, if any.
pub fn side_question_runner() -> Option<std::sync::Arc<dyn SideQuestionRunner>> {
    SIDE_QUESTION_RUNNER
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The installed `/ultraplan` launcher, if any.
pub fn ultraplan_launcher() -> Option<std::sync::Arc<dyn UltraplanLauncher>> {
    ULTRAPLAN_LAUNCHER
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// The `AppState` fields `launchUltraplan` reads before it will start anything
/// (ultraplan.tsx:260-269).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UltraplanStatus {
    /// `ultraplanSessionUrl` — a poll is already running.
    pub session_url: Option<String>,
    /// `ultraplanLaunching` — a teleport is in flight.
    pub launching: bool,
}

/// The front end's view of an in-flight ultraplan, so `/ultraplan` can answer
/// the "already polling / already launching" question with real state instead
/// of a guess. Legacy keeps these two fields in `AppState` and mutates them
/// from `launchDetached` (ultraplan.tsx:280-283, 354-358) and `stopUltraplan`
/// (:207-212); the front end that owns a launcher installs the same facts here.
static ULTRAPLAN_STATUS: std::sync::RwLock<UltraplanStatus> =
    std::sync::RwLock::new(UltraplanStatus {
        session_url: None,
        launching: false,
    });

/// Record the ultraplan session facts for the next `/ultraplan` dispatch.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_ultraplan_status(status: UltraplanStatus) {
    let mut slot = ULTRAPLAN_STATUS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = status;
}

/// The currently recorded ultraplan session facts.
pub fn ultraplan_status() -> UltraplanStatus {
    ULTRAPLAN_STATUS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// What the forked agent came back with, mirroring the four shapes
/// `extractSideQuestionResponse` (sideQuestion.ts:125-155) distinguishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SideQuestionOutcome {
    /// One or more non-empty `text` blocks, joined by `\n\n` and trimmed.
    Text(String),
    /// No text, but the model emitted a `tool_use` block; `Option` is its
    /// name when the caller could read one.
    ToolUse(Option<String>),
    /// No assistant content at all, but a `system`/`api_error` message exists;
    /// the string is `formatAPIError(error)`.
    ApiError(String),
    /// Neither — legacy assigns `null`, which renders `No response received`.
    Empty,
}

/// The production [`SideQuestionRunner`]: one tool-free provider turn over a
/// sibling [`crate::api::ApiClient`] built from the session's settings.
///
/// Legacy `runSideQuestion` forks the parent agent so the request inherits its
/// cache-safe prefix (`getLastCacheSafeParams` + `runForkedAgent`,
/// `sideQuestion.ts:53-102`): the parent's system prompt, user/system context
/// and message history, with every tool denied and `maxTurns: 1`. This seam's
/// [`SideQuestionRunner::answer`] carries only the wrapped question, so the
/// port sends that as one user turn. The narrowing is deliberate and visible:
/// a standalone question behaves like legacy, while a question that depends on
/// the live conversation cannot see it. Everything the command itself decides
/// — prompt wrapping, response extraction, every displayed string — is
/// unchanged and tested separately.
pub struct ApiSideQuestionRunner {
    client: crate::api::ApiClient,
}

impl ApiSideQuestionRunner {
    pub fn new(client: crate::api::ApiClient) -> Self {
        Self { client }
    }
}

/// The request options a side question inherits from the live session.
///
/// Legacy `runSideQuestion` forks the parent agent (`sideQuestion.ts:53-102`),
/// so the forked turn carries the parent's `thinkingConfig` and resolved
/// effort. The slash dispatcher has no registry/client to ask, so the values
/// are read back from the same busy-effort snapshot `main.rs` publishes for a
/// normal turn. `tools` stays empty: `runForkedAgent` denies every tool and
/// caps the child at one turn. `task_budget` stays unset: a one-off question is
/// not part of the session's compaction accounting.
fn side_question_options() -> crate::api::RichOptions {
    let mut options = crate::api::RichOptions::default();
    if let Some(fields) = crate::tty::pending_effort::session_request_effort() {
        options.reasoning_effort = fields.level;
        options.thinking_mode = fields.thinking;
        options.thinking_budget_tokens = fields.budget;
    }
    options
}

impl SideQuestionRunner for ApiSideQuestionRunner {
    fn answer(&self, wrapped_question: &str) -> std::result::Result<SideQuestionOutcome, String> {
        // `/model` swaps the main client live and the front end refreshes the
        // thread-local runtime after every action; following it here keeps the
        // side question on the model the session is actually running.
        if let Some(model) = slash_model_override() {
            let _ = self.client.set_model(model);
        }
        // `runForkedAgent` sends no tools and caps at one turn
        // (`sideQuestion.ts:70-84`); `RichOptions::default()` carries an empty
        // tool list, so the provider sees a tool-free request. Legacy forks the
        // parent agent, so the side question also inherits the parent's effort
        // and thinking config rather than running at the provider default.
        let messages = [crate::api::RichMessage::user(wrapped_question)];
        let options = side_question_options();
        let cancel = crate::api::CancellationToken::new();
        // `stream_rich` is the reader every production turn uses
        // (`main.rs:14217`); a side question is one more streamed turn with an
        // emit closure that has nothing to render.
        let turn = self
            .client
            .stream_rich(&messages, &options, &cancel, |_| {})
            .map_err(|error| format!("{error:#}"))?;
        Ok(side_question_outcome(&turn))
    }
}

/// `extractSideQuestionResponse` (`sideQuestion.ts:125-155`) over the rich turn
/// [`ApiSideQuestionRunner`] receives.
///
/// The legacy function flattens assistant content across the per-block
/// messages and tests text first, then `tool_use`, then a `system`/`api_error`.
/// The Rust turn carries all blocks in one [`crate::api::ProviderTurn`], so the
/// same order is taken from `content`/`status`: text blocks joined by `\n\n`
/// and trimmed, a tool call when no text survived, and the provider's terminal
/// failure reason when neither exists. A completed no-content turn is
/// [`SideQuestionOutcome::Empty`], which renders `No response received`,
/// exactly legacy's `null`.
fn side_question_outcome(turn: &crate::api::ProviderTurn) -> SideQuestionOutcome {
    let text = turn
        .content
        .iter()
        .filter_map(|block| match block {
            crate::api::ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = text.trim();
    if !text.is_empty() {
        return SideQuestionOutcome::Text(text.to_owned());
    }
    if let Some(crate::api::ContentBlock::ToolUse(call)) = turn
        .content
        .iter()
        .find(|block| matches!(block, crate::api::ContentBlock::ToolUse(_)))
    {
        return SideQuestionOutcome::ToolUse(Some(call.name.clone()));
    }
    turn.status
        .failure_reason()
        .map_or(SideQuestionOutcome::Empty, |reason| {
            SideQuestionOutcome::ApiError(reason.to_owned())
        })
}

/// Install the production `/btw` runner from the session's provider client.
///
/// The front end calls this once after it builds the main [`ApiClient`]
/// (`main.rs`, the `run()` setup). The runner gets its own client reconstructed
/// from `settings_snapshot()` — the in-tree precedent for a seam that needs an
/// owned, `'static` client (`main.rs:1618`, `install_child_runner`) — so a
/// credential refresh or `/model` swap observed by the main client is visible
/// to the next side question rather than frozen at construction.
///
/// Returns whether a runner was installed. A client that cannot be rebuilt
/// (missing credential or unsupported provider) leaves the slot empty, which
/// keeps [`btw_text`]'s honest "no runner is wired" bail instead of pretending
/// a broken client can answer.
pub fn install_api_side_question_runner(client: &crate::api::ApiClient) -> bool {
    let mut runner_client = match crate::api::ApiClient::new_for_provider(
        client.settings_snapshot(),
        client.provider(),
    ) {
        Ok(runner_client) => runner_client.with_query_source("side_question"),
        Err(_) => return false,
    };
    if let Some(refresher) = client.credential_refresher() {
        runner_client.enable_oauth_refresh_with(refresher);
    }
    set_side_question_runner(Some(std::sync::Arc::new(ApiSideQuestionRunner::new(
        runner_client,
    ))));
    true
}

/// `/btw <question>` — legacy `src/commands/btw/`.
///
/// Class A for the local logic (usage text, `btwUseCount` bump, wrapped prompt,
/// every response/error string) and Class C for the forked request, which needs
/// a cache-safe single-turn fork; with no runner installed the command says so
/// instead of answering from the main conversation. Legacy is `local-jsx`, so
/// `src/main.tsx:2628` never dispatches it headless and the piped refusal
/// wording is ours, matching the other local-jsx handlers in this file.
pub fn btw_text(
    state: &SlashState,
    argument: &str,
    runner: Option<&dyn SideQuestionRunner>,
) -> Result<String> {
    if state.non_interactive {
        bail!(
            "/btw is unavailable in a non-interactive session; it answers in a dismissible TUI overlay"
        )
    }
    let question = argument.trim();
    if question.is_empty() {
        return Ok("Usage: /btw <your question>".to_owned());
    }
    // Legacy bumps the counter before the fork runs, so an answered and an
    // errored question both count (btw.tsx:237-240).
    state.bump_config_counter("btwUseCount")?;
    let Some(runner) = runner else {
        bail!(
            "/btw cannot answer: the legacy command forks a single-turn, tool-free agent through the parent's cached prompt (getLastCacheSafeParams + runForkedAgent), and no side-question runner is wired in this process. Ask the question in the main conversation instead."
        )
    };
    // Legacy sends the wrapped prompt, not the bare question (sideQuestion.ts:61-96).
    let wrapped = btw_wrapped_question(question);
    match runner.answer(&wrapped) {
        Ok(SideQuestionOutcome::Text(text)) => Ok(text),
        Ok(SideQuestionOutcome::ToolUse(name)) => Ok(format!(
            "(The model tried to call {} instead of answering directly. Try rephrasing or ask in the main conversation.)",
            name.unwrap_or_else(|| "a tool".to_owned())
        )),
        Ok(SideQuestionOutcome::ApiError(error)) => Ok(format!(
            // `(API error: ${formatAPIError(apiErr.error)})`
            // (`src/utils/sideQuestion.ts:148-152`).
            "(API error: {})",
            crate::api::legacy_side_question_error_text(&error)
        )),
        Ok(SideQuestionOutcome::Empty) => Ok("No response received".to_owned()),
        // btw.tsx:106 `errorMessage(err) || "Failed to get response"`.
        Err(error) if !error.trim().is_empty() => Ok(error),
        Err(_) => Ok("Failed to get response".to_owned()),
    }
}

/// The two `/btw` scroll/dismiss hint lines the overlay prints once an answer
/// or an error is on screen (`btw.tsx:128-131`, `:162-168`). Kept as one
/// helper so the header text and the `·` separators stay byte-exact.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn btw_overlay_hint_text(question: &str) -> String {
    format!(
        "/btw {question}\n{FIGURE_UP_ARROW}/{FIGURE_DOWN_ARROW} to scroll \u{b7} Space, Enter, or Escape to dismiss"
    )
}

// ---------------------------------------------------------------------------
// /ultraplan — `src/commands/ultraplan.tsx`
//
// Gate first, because it decides reachability: the command declares
// `isEnabled: () => "external" === 'ant'` (ultraplan.tsx:466) and is only
// `require`d when `feature('ULTRAPLAN')` is set (src/commands.ts:108-110).
// Both legs are false in this restored external build, so legacy does **not**
// expose `/ultraplan` at all. `SlashGates::ultraplan_enabled` models the pair
// and defaults to false; with it closed the Rust CLI reports the same thing
// legacy users see — an unknown command name — rather than inventing a launch.
// ---------------------------------------------------------------------------

/// `CCR_TERMS_URL` (ultraplan.tsx:25).
pub const CCR_TERMS_URL: &str = "https://code.claude.com/docs/en/claude-code-on-the-web";

/// `DEFAULT_INSTRUCTIONS` (ultraplan.tsx:46-48): the bundler inlines
/// `src/utils/ultraplan/prompt.txt` as a string and `.trimEnd()` is applied.
/// The text is vendored under `rust/prompts/` so a standalone build needs no
/// legacy tree; [`ultraplan_instructions`] applies the `trimEnd()` the legacy
/// constant carries.
const ULTRAPLAN_PROMPT_RAW: &str = include_str!("prompts/ultraplan.txt");

/// The `ULTRAPLAN_INSTRUCTIONS` constant (ultraplan.tsx:56) — the inlined
/// prompt with trailing whitespace removed, i.e. JS `.trimEnd()`.
pub fn ultraplan_instructions() -> &'static str {
    ULTRAPLAN_PROMPT_RAW.trim_end()
}

/// `buildUltraplanPrompt` (ultraplan.tsx:63-73) — assemble the initial CCR user
/// message. `seedPlan` and `blurb` stay outside the system-reminder wrapper.
pub fn build_ultraplan_prompt(blurb: &str, seed_plan: Option<&str>) -> String {
    let seed = seed_plan.unwrap_or("");
    let mut parts: Vec<String> = Vec::new();
    if !seed.is_empty() {
        parts.push("Here is a draft plan to refine:".to_owned());
        parts.push(String::new());
        parts.push(seed.to_owned());
        parts.push(String::new());
    }
    parts.push(ultraplan_instructions().to_owned());
    if !blurb.is_empty() {
        parts.push(String::new());
        parts.push(blurb.to_owned());
    }
    parts.join("\n")
}

/// `buildLaunchMessage` (ultraplan.tsx:185-188).
pub fn ultraplan_launch_message(disconnected_bridge: bool) -> String {
    let prefix = if disconnected_bridge {
        format!("{REMOTE_CONTROL_DISCONNECTED_MSG} ")
    } else {
        String::new()
    };
    format!("{FIGURE_DIAMOND_OPEN} ultraplan\n{prefix}Starting Claude Code on the web…")
}

/// `buildSessionReadyMessage` (ultraplan.tsx:189-191).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ultraplan_session_ready_message(url: &str) -> String {
    format!(
        "{FIGURE_DIAMOND_OPEN} ultraplan \u{b7} Monitor progress in Claude Code on the web {url}\nYou can continue working \u{2014} when the {FIGURE_DIAMOND_OPEN} fills, press {FIGURE_DOWN_ARROW} to view results"
    )
}

/// `buildAlreadyActiveMessage` (ultraplan.tsx:192-194).
pub fn ultraplan_already_active_message(url: Option<&str>) -> String {
    match url {
        Some(url) => format!(
            "ultraplan: already polling. Open {url} to check status, or wait for the plan to land here."
        ),
        None => "ultraplan: already launching. Please wait for the session to start.".to_owned(),
    }
}

/// `/ultraplan [prompt]` — legacy `src/commands/ultraplan.tsx`.
///
/// Class A for the pure strings (usage block, prompt assembly, the three
/// message builders) and Class C for the launch, which needs the remote-session
/// client. The `feature`/`isEnabled` gate is honoured: with
/// `gates.ultraplan_enabled` closed nothing launches, matching legacy hiding the
/// command entirely. Legacy is `local-jsx`, so `src/main.tsx:2628` never
/// dispatches it headless.
pub fn ultraplan_text(
    state: &SlashState,
    argument: &str,
    status: &UltraplanStatus,
    launcher: Option<&dyn UltraplanLauncher>,
) -> Result<String> {
    if !state.gates.ultraplan_enabled {
        bail!(
            "/ultraplan is unavailable: legacy registers it only when the ULTRAPLAN build feature is set and its isEnabled() is the literal `\"external\" === 'ant'` (src/commands/ultraplan.tsx:461-470, src/commands.ts:108-110), both false in this restored build. Set CODENESS_ULTRAPLAN_ENABLED=1 to exercise the ported command locally."
        )
    }
    if state.non_interactive {
        bail!(
            "/ultraplan is unavailable in a non-interactive session; legacy filters local-jsx commands out of headless runs (src/main.tsx:2628)"
        )
    }
    // `launchUltraplan` checks the active/launching guard before the usage
    // branch only in the argument path (`call` :431-443); the bare path reaches
    // the same guard inside `launchUltraplan` (:264) before it prints usage.
    if status.session_url.is_some() || status.launching {
        return Ok(ultraplan_already_active_message(
            status.session_url.as_deref(),
        ));
    }
    let blurb = argument.trim();
    if blurb.is_empty() {
        // `!blurb && !seedPlan` → the usage block, no event and no dialog
        // (ultraplan.tsx:270-276).
        return Ok(ultraplan_usage_text());
    }
    let Some(launcher) = launcher else {
        // The legacy launch teleports the conversation and polls the remote
        // session; with no client, say so instead of printing a launch message
        // that launches nothing. The prompt that *would* be sent is built by
        // the ported pure function above and reported here for real.
        let prompt = build_ultraplan_prompt(blurb, None);
        bail!(
            "ultraplan: cannot launch remote session —\nThe Rust CLI has no Claude Code on the web client: checkRemoteAgentEligibility, teleportToRemote and the 30-minute ExitPlanMode poll (src/commands/ultraplan.tsx:294-410) are not migrated, so nothing was created. The {}-character remote prompt is assembled locally and was not sent.",
            prompt.encode_utf16().count()
        )
    };
    let url = launcher.launch(blurb, None)?;
    let _ = url;
    Ok(ultraplan_launch_message(false))
}

/// The bare-`/ultraplan` usage block (ultraplan.tsx:272-275), joined by `\n`
/// exactly as legacy's array does. The backslash-escaped angle brackets are
/// legacy's, because the text renders through `<Markdown>`.
pub fn ultraplan_usage_text() -> String {
    [
        "Usage: /ultraplan \\<prompt\\>, or include \"ultraplan\" anywhere",
        "in your prompt",
        "",
        "Advanced multi-agent plan mode with the configured Quality tier.",
        "Runs in Claude Code on the web. When the plan is ready,",
        "you can execute it in the web session or send it back here.",
        "Terminal stays free while the remote plans.",
        "Requires /login.",
        "",
        &format!("Terms: {CCR_TERMS_URL}"),
    ]
    .join("\n")
}

/// The global Codeness home used by source-document readers.
fn legacy_config_dir() -> std::path::PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(crate::config::home_dir)
        .map(|path| path.join(".codeness"))
        .unwrap_or_else(|| std::path::PathBuf::from(".codeness"))
}

/// The settings view [`SlashState::at`] pins `/voice`'s language-hint counters
/// to: the caller's config home, with a `legacy/` sibling so the global config
/// the counters live in (`legacy/.claude.json`) stays under the same directory
/// instead of resolving to the operator's real `~/.codeness`.
fn voice_language_paths_for(
    config_home: &std::path::Path,
    project: &std::path::Path,
) -> crate::config::SettingsPaths {
    crate::config::SettingsPaths::from_parts(
        config_home,
        config_home.join("legacy"),
        project,
        config_home.join("managed"),
    )
}
/// Per-dispatch facts only the front-end loop knows: which session is active,
/// which model it resolved, and whether stdin is a pipe. `SlashState::resolve`
/// cannot infer them, so the loop installs them and `None`/`false` is the
/// honest default when nothing was installed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlashRuntime {
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub non_interactive: bool,
    /// `--disable-slash-commands`: the slash surface advertises and resolves
    /// nothing (legacy `main.tsx:2627-2628` / `REPL.tsx:868-869`). Installed by
    /// `main.rs` from the parsed flag, read by `slash::{suggestions,dispatch}`.
    pub disable_slash_commands: bool,
    /// Redirect every wave command's configuration and data home. Production
    /// loops never set it (the print path installs `None`); a test installs
    /// a throwaway directory here so that dispatching a writing or deleting
    /// command cannot touch the real `~/.codeness`.
    pub config_home_override: Option<std::path::PathBuf>,
    /// `getChromeFlagOverride()`: `--chrome` / `--no-chrome` as the front end
    /// parsed them. `Some(true)` is currently unreachable because `--chrome`
    /// is refused, but the field mirrors the legacy session state so `/chrome`
    /// can honor `--no-chrome`.
    pub chrome_flag: Option<bool>,
    /// `getSessionBypassPermissionsMode()`, resolved from the run's permission
    /// mode when the loop installs this runtime.
    pub session_bypass_permissions: bool,
}

thread_local! {
    static SLASH_RUNTIME: std::cell::RefCell<SlashRuntime> =
        const { std::cell::RefCell::new(SlashRuntime {
            session_id: None,
            model: None,
            non_interactive: false,
            disable_slash_commands: false,
            config_home_override: None,
            chrome_flag: None,
            session_bypass_permissions: false,
        }) };
}

/// Install the runtime for this dispatch and return the previous one, so a
/// caller can restore it exactly.
pub fn install_slash_runtime(runtime: SlashRuntime) -> SlashRuntime {
    SLASH_RUNTIME.with(|slot| {
        let mut slot = slot.borrow_mut();
        std::mem::replace(&mut *slot, runtime)
    })
}

/// The active runtime.
pub fn slash_runtime() -> SlashRuntime {
    SLASH_RUNTIME.with(|slot| slot.borrow().clone())
}

/// The active session id, if the loop installed one.
pub fn slash_session_id() -> Option<String> {
    slash_runtime().session_id
}

/// The model the loop resolved for this session.
pub fn slash_model_override() -> Option<String> {
    slash_runtime().model
}

/// The configuration home a wave command should use: a test's throwaway
/// directory when one was installed, otherwise the real `~/.codeness`. The
/// front-end loop never sets this, so production always resolves normally.
pub fn slash_config_home() -> Option<std::path::PathBuf> {
    slash_runtime().config_home_override.clone()
}

/// Whether the session is non-interactive. The front-end loop installs the
/// authoritative value; before it does, a piped stdin is the same signal the
/// legacy bootstrap uses, so the `supportsNonInteractive: false` commands stay
/// gated on the `-p` path too.
pub fn slash_non_interactive() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return true;
    }
    slash_runtime().non_interactive
}

/// Whether `--disable-slash-commands` was installed for this dispatch
/// (legacy `main.tsx:1140` `options.disableSlashCommands`).
pub fn slash_disable_slash_commands() -> bool {
    slash_runtime().disable_slash_commands
}

/// The paste-cache directory (`pasteStore.ts:8` `PASTE_STORE_DIR =
/// 'paste-cache'`), under the resolved config home (`getClaudeConfigHomeDir()`,
/// `pasteStore.ts:13-15`; Rust resolves the same home through
/// `config::codeness_home()`). Small and pure so both the sweep and its tests
/// can name the one directory the cache lives in.
pub fn paste_store_dir_in(codeness_home: &std::path::Path) -> std::path::PathBuf {
    codeness_home.join("paste-cache")
}

/// The mtime cutoff (`cleanup.ts:25-31` `getCutoffDate()`) `cleanup_old_pastes_in`
/// prunes against, resolved from the settings chain the caller assembled.
/// Reuses `config::cleanup_cutoff_date_ms`, which already encodes the
/// `cleanupPeriodDays ?? 30` default, the saturation behaviour for absurd
/// retentions, and `0` meaning "cutoff is now".
pub fn paste_cutoff_in(
    paths: &config::SettingsPaths,
    enabled: &[config::SettingSource],
    policy: &config::PolicySources,
    now_ms: u64,
) -> u64 {
    config::cleanup_cutoff_date_ms(paths, enabled, policy, now_ms)
}

/// `cleanupOldPastes` (`pasteStore.ts:76-104`): delete every `*.txt` file in
/// the paste-cache whose `mtime < cutoff_ms` (strictly, so a file exactly at
/// the cutoff survives), swallowing per-file errors. A missing directory
/// returns silently (`readdir` failure is "nothing to clean up",
/// `pasteStore.ts:81-85`). Reuses `config::cleanup_old_files_in_dir`, which
/// carries the flat-directory scan, the `.txt` filter, the strict-`<` age
/// rule and per-entry error isolation the legacy loop implements inline.
/// The caller applies the settings-error skip guard first, as
/// `cleanupOldMessageFilesInBackground` does (`cleanup.ts:576-585`); this
/// function is the bare sweep, so a test can state the age rule without
/// assembling a settings chain.
pub fn cleanup_old_pastes_in(paste_dir: &std::path::Path, cutoff_ms: u64) -> config::CleanupResult {
    config::cleanup_old_files_in_dir(paste_dir, cutoff_ms, "txt")
}

/// The once-per-process latch (`needsCleanup`, `backgroundHousekeeping.ts:52`).
/// `startBackgroundHousekeeping` runs its very-slow operations in a function
/// that re-schedules itself while the user is active, and the `needsCleanup`
/// flag is what makes the paste/message sweeps inside it fire exactly once
/// per process even when that rescheduling stretches a session past several
/// 10-minute delays. `AtomicBool::swap` claims the slot before any filesystem
/// work runs, so a second caller in the same process — a repeated
/// `run()`-level call or a future timer — always loses, and the losing call
/// never touches the disk.
static PASTE_SWEEP_CLAIMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Claim the once-per-process paste-sweep slot. Returns `true` for the first
/// caller in the process (the one that must run the sweep) and `false` for
/// every later caller. Separated from the sweep itself so the latch is
/// unit-testable without touching the real home directory.
fn claim_paste_sweep() -> bool {
    !PASTE_SWEEP_CLAIMED.swap(true, std::sync::atomic::Ordering::AcqRel)
}

/// Run the paste sweep once per process, behind the settings-error skip
/// guard (`cleanup_should_skip_for_setting_errors`, `config.rs:5224`), and
/// return the counts it produced. Only the first caller in the process does
/// any filesystem work; later callers return `None` without touching the
/// paste-cache at all. The home directory and the current time are
/// parameterised so tests can point the sweep at a throwaway tree and a
/// fixed clock rather than the operator's real `~/.codeness`.
///
/// The 24-hour recurring interval in legacy covers npm-cache and version
/// cleanup ONLY (`backgroundHousekeeping.ts:84-91`) — the paste sweep is never
/// part of it, so this function is deliberately not periodic: once per
/// process is the whole of the contract.
pub fn run_paste_sweep_once(
    codeness_home: Option<&std::path::Path>,
    paths: Option<&config::SettingsPaths>,
    enabled: &[config::SettingSource],
    policy: &config::PolicySources,
    now_ms: u64,
) -> Option<config::CleanupResult> {
    // Cheap exit first: if the latch is already taken, do no filesystem work
    // and do not even resolve the home directory.
    if !claim_paste_sweep() {
        return None;
    }
    // Resolve the settings chain once, then run the skip guard against the
    // same value the cutoff is computed from, so the two cannot disagree
    // about which settings document decided.
    let resolved_paths;
    let paths = match paths {
        Some(paths) => paths,
        None => {
            let Some(resolved) = config::SettingsPaths::resolve_with_settings(None).ok() else {
                return Some(config::CleanupResult {
                    removed: 0,
                    errors: 0,
                });
            };
            resolved_paths = resolved;
            &resolved_paths
        }
    };
    if config::cleanup_should_skip_for_setting_errors(paths, enabled, policy) {
        return Some(config::CleanupResult {
            removed: 0,
            errors: 0,
        });
    }
    let cutoff_ms = paste_cutoff_in(paths, enabled, policy, now_ms);
    let paste_dir = match codeness_home {
        Some(home) => paste_store_dir_in(home),
        None => {
            let home = config::codeness_home()?;
            paste_store_dir_in(&home)
        }
    };
    Some(cleanup_old_pastes_in(&paste_dir, cutoff_ms))
}


















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 








































































































































































































































































































































































































































































































































 


































 



















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 





















































































































































































































































































































































































































































































 

/// Startup paste sweep — the once-per-process arm of legacy's housekeeping.
///
/// Legacy: `startBackgroundHousekeeping()` (`src/utils/backgroundHousekeeping.ts:31-94`)
/// runs `runVerySlowOps` once after a 10-minute delay (`:77-80`), and that call's
/// `needsCleanup` arm (`:57-60`) invokes `cleanupOldMessageFilesInBackground(...)`.
/// That function then calls `cleanupOldPastes(getCutoffDate())`
/// (`src/utils/cleanup.ts:594`, `getCutoffDate` at `:25-31` over
/// `DEFAULT_CLEANUP_PERIOD_DAYS = 30` at `:23`). The 24h interval (`:85-93`) recurs
/// ONLY the npm-cache + versions sweep, under `USER_TYPE === 'ant'`; it never
/// touches pastes. So pastes are pruned at most once per process, on the slow-ops
/// clock — never on the 24h clock.
///
/// `cleanupOldPastes` (`src/utils/pasteStore.ts:76-104`): readdir the paste dir
/// (missing dir returns silently), skip non-`.txt` names, delete when
/// `stat.mtimeMs < cutoff`, swallowing per-file errors.
///
/// This port's cutoff is computed in `config` — `cleanup_cutoff_date_ms`
/// (`config.rs:5192`) — which already encodes `getCutoffDate()`'s default and the
/// settings-error skip guard (`cleanup_should_skip_for_setting_errors`,
/// `config.rs:5224`, mirroring `cleanup.ts:576-585`). The sweep here reuses those
/// two and the `config::cleanup_old_files_in_dir` walker (`config.rs:5255`),
/// whose missing-dir-returns-zeros and per-file-error-isolation shapes already
/// match `pasteStore.ts:80-103` line for line; what stays local is the `.txt`
/// filter, because `cleanup_old_files_in_dir` filters by path extension and a
/// paste hash file is `<16-hex>.txt` while its sibling is checked by extension
/// the same way.
///
/// Scope: the Rust-native paste cache, `<codeness_home>/paste-cache/`
/// (`pasteStore.ts:8` is `paste-cache` under the config home; the Rust config
/// home is `config::SettingsPaths::codeness_home`, `~/.codeness`). Legacy's other
/// sweeps (message files, session files, plans, debug logs) are deliberately
/// NOT reproduced — the task scoped this lane to pastes only.
// `cleanup_old_pastes_in` and the parameterized `paste_cutoff_in` are defined
// once at the top of this file (lines ~15033-15055); the paste lane's variants
// at those lines differ only in visibility. Keep the second copies' names
// unique by delegating: see `paste_cutoff_in_2arg` below for test callers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn paste_cutoff_in_2arg(paths: &config::SettingsPaths, now_ms: u64) -> u64 {
    config::cleanup_cutoff_date_ms(
        paths,
        &config::enabled_setting_sources(),
        &config::local_policy_sources(paths),
        now_ms,
    )
}

/// Skip guard for the same injected `paths` — mirrors
/// `cleanup.ts:576-585` (an invalid settings document with an explicit
/// `cleanupPeriodDays` means "do not delete").
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn paste_cleanup_should_skip(paths: &config::SettingsPaths) -> bool {
    config::cleanup_should_skip_for_setting_errors(
        paths,
        &config::enabled_setting_sources(),
        &config::local_policy_sources(paths),
    )
}

/// One prune of the Rust-native paste cache, synchronously. Returns the
/// [`config::CleanupResult`] so tests can assert on counts; the spawn wrapper
/// below discards it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn sweep_old_pastes_in(
    paths: &config::SettingsPaths,
    paste_dir: &std::path::Path,
    now_ms: u64,
) -> config::CleanupResult {
    if paste_cleanup_should_skip(paths) {
        return config::CleanupResult {
            removed: 0,
            errors: 0,
        };
    }
    let cutoff_ms = paste_cutoff_in_2arg(paths, now_ms);
    cleanup_old_pastes_in(paste_dir, cutoff_ms)
}

/// Now in milliseconds since the epoch, for the cutoff.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Resolve `SettingsPaths` and run the paste sweep, once per process.
///
/// This is the production entry point and it runs the **same** implementation
/// the tests exercise: [`run_paste_sweep_once`] with the settings chain resolved
/// from the environment. An earlier revision had two independent sweeps — this
/// one ran on startup with no latch, while `run_paste_sweep_once` (which *does*
/// take the latch) had no production caller — so the once-per-process contract
/// pinned by `tests/paste_lane_r119.rs` held only in tests.
///
/// The inputs following `CODENESS_CONFIG_DIR` are the defaults
/// `SettingsPaths::resolve_with_settings` would pick for a normal start: every
/// settings source enabled and no managed policy. A `SettingsPaths` resolution
/// failure is swallowed — the sweep is bookkeeping and must never take startup
/// down with it (legacy's `cleanupOldPastes` swallows its own readdir failure
/// the same way, `pasteStore.ts:80-85`).
fn sweep_old_pastes_from_env() {
    let _ = run_paste_sweep_once(
        None,
        None,
        &config::SettingSource::ALL,
        &config::PolicySources::default(),
        now_millis(),
    );
}

/// Spawn the paste sweep on a detached thread and never join it — the same
/// shape as the plugin-orphan sweep at `main.rs:725-729`. Legacy's headless
/// exit path hard-exits (`print.ts:971` → `gracefulShutdown.ts:522` →
/// `process.exit`), so a pending sweep is cut short there too; joining here
/// would make Rust wait for a drain legacy never waits for.
///
/// Wiring (orchestrator, `main.rs` — this lane does not edit that file): call
/// this next to the existing sweep, inside the same `if !options.bare` guard,
/// immediately after the `plugin-orphan-cleanup` spawn at `main.rs:725-729`:
///
/// ```rust
/// // Paste sweep — legacy `startBackgroundHousekeeping()`'s once-per-process
/// // `cleanupOldMessageFilesInBackground()` -> `cleanupOldPastes(getCutoffDate())`
/// // (`src/utils/cleanup.ts:594`, `src/utils/pasteStore.ts:76-104`). Pastes are
/// // pruned once per process, never on the 24h interval (that interval recurs
/// // only the npm-cache + versions sweep, `backgroundHousekeeping.ts:85-93`).
/// // Same detached shape as the plugin sweep above.
/// crate::commands::spawn_paste_cleanup_sweep();
/// ```
pub(crate) fn spawn_paste_cleanup_sweep() {
    let _ = std::thread::Builder::new()
        .name("paste-cleanup-sweep".to_owned())
        .spawn(move || {
            sweep_old_pastes_from_env();
        });
}













































































































































































 















































































































































































































































































































































































































































































































































































































































































































































































 









































































































































 




























































 
