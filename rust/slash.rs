use anyhow::{Result, bail};

use crate::command_registry::{self, Availability};

// `/insights` lives in `rust/insights.rs`. This lane does not own `main.rs`, so
// the module is declared at its dispatch site instead of the crate root; the
// module path is therefore `crate::slash::insights`. Moving the declaration to
// `main.rs` later only requires changing the `insights::` call sites below.
#[path = "insights.rs"]
pub(crate) mod insights;

#[derive(Debug, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub name: &'a str,
    pub arguments: &'a str,
    pub is_mcp: bool,
}

/// The marker legacy appends to every MCP prompt's `userFacingName()`
/// (`src/services/mcp/client.ts:2063`) and the one the parser strips back off
/// (`src/utils/slashCommandParsing.ts:45-50`). Kept as a constant because the
/// listing, the parse and the resolution all have to spell it identically.
const MCP_COMMAND_MARKER: &str = " (MCP)";

/// The slash surface a headless (`-p`) legacy run advertises in
/// `system/init` and is willing to execute.
///
/// Legacy filters its interactive command catalog down to this list before a
/// print-mode query starts; anything else takes the unknown-skill path and
/// yields `result: "Unknown skill: <name>"` (probed 2026-11-24 against
/// `src/bootstrap-entry.ts -p "/status" --output-format stream-json
/// --verbose`). The order is legacy's wire order and is also the order this
/// port emits, so a consumer diffing the array sees identical bytes.
pub const HEADLESS_SLASH_COMMANDS: [&str; 15] = [
    "update-config",
    "debug",
    "simplify",
    "batch",
    "context-search",
    "compact",
    "context",
    "cost",
    "heapdump",
    "init",
    "pr-comments",
    "release-notes",
    "review",
    "security-review",
    "insights",
];

/// Is `name` part of the headless surface? Names are compared without the
/// leading slash, matching [`Parsed::name`].
pub fn headless_allows(name: &str) -> bool {
    HEADLESS_SLASH_COMMANDS.contains(&name)
}

/// The headless command name of `input`, or `None` when the input is not a
/// command at all.
///
/// `//text` is legacy's literal-prompt escape (it is sent to the model with a
/// single slash), so it must NOT be gated as a command the way `/text` is.
pub fn headless_command_name(input: &str) -> Option<&str> {
    let trimmed = input.trim();
    if trimmed.starts_with("//") {
        return None;
    }
    parse(trimmed).map(|parsed| parsed.name)
}

/// Return dynamic slash suggestions without executing a command.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestions(prefix: &str) -> Result<Vec<command_registry::DiscoveredCommand>> {
    suggestions_in(&std::env::current_dir()?, prefix)
}

/// Injectable suggestion lookup used by terminal frontends and tests.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestions_in(
    project: &std::path::Path,
    prefix: &str,
) -> Result<Vec<command_registry::DiscoveredCommand>> {
    suggestions_in_with_plugins(project, prefix, &[])
}

/// Injectable suggestion lookup including explicit session-only plugin dirs.
pub fn suggestions_in_with_plugins(
    project: &std::path::Path,
    prefix: &str,
    plugin_dirs: &[std::path::PathBuf],
) -> Result<Vec<command_registry::DiscoveredCommand>> {
    // `--disable-slash-commands` (`src/main.tsx:2627-2628`, `REPL.tsx:868-869`)
    // empties the command list the typeahead reads, so there is nothing to
    // suggest. No error: legacy renders an empty completion list.
    if crate::commands::slash_disable_slash_commands() {
        return Ok(Vec::new());
    }
    Ok(command_registry::suggestions_with_plugins(
        project,
        prefix,
        plugin_dirs,
    ))
}

/// Match the legacy literal-space parsing contract (tabs are not separators).
pub fn parse(input: &str) -> Option<Parsed<'_>> {
    // Match the legacy parser: trim surrounding whitespace, then preserve
    // tabs/newlines inside the command name or arguments as input data.
    let trimmed = input.trim();
    let body = trimmed.strip_prefix('/')?;
    let mut words = body.split(' ');
    let name = words.next()?;
    if name.is_empty() {
        return None;
    }
    let mut rest = &body[name.len()..];
    rest = rest.strip_prefix(' ').unwrap_or(rest);
    let is_mcp = rest.starts_with("(MCP) ") || rest == "(MCP)";
    let arguments = if is_mcp {
        rest.strip_prefix("(MCP)")
            .unwrap()
            .strip_prefix(' ')
            .unwrap_or("")
    } else {
        rest
    };
    Some(Parsed {
        name,
        arguments,
        is_mcp,
    })
}

/// The command breadcrumb legacy puts in its own user message before a
/// user-invocable prompt command's body: `formatSlashCommandLoadingMetadata`
/// (`src/utils/processUserInput/processSlashCommand.tsx:792-796`). The
/// `<command-args>` line appears only when the invocation carried arguments.
pub fn command_loading_metadata(name: &str, arguments: &str) -> String {
    let mut metadata =
        format!("<command-message>{name}</command-message>\n<command-name>/{name}</command-name>");
    if !arguments.is_empty() {
        metadata.push_str("\n<command-args>");
        metadata.push_str(arguments);
        metadata.push_str("</command-args>");
    }
    metadata
}

/// Expand one prompt-type command the way legacy's `processSlashCommand`
/// does: a metadata user message followed by the command body. Both are user
/// messages, and the API seam joins adjacent user turns by appending `"\n"` to
/// the previous text block (`src/utils/messages.ts:2505-2515`), so the
/// model-visible bytes are `metadata + "\n" + body`.
pub fn prompt_command(name: &str, arguments: &str, body: &str) -> Action {
    Action::Prompt(format!(
        "{}\n{body}",
        command_loading_metadata(name, arguments)
    ))
}

impl Eq for crate::skills::SkillInvocation {}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    NotSlash,
    Prompt(String),
    Skill(crate::skills::SkillInvocation),
    SetModel(String),
    Resume(Option<String>),
    Branch(String),
    Export(String),
    Rename(String),
    Copy(String),
    Provider(String),
    Status,
    Context,
    Diff,
    Plan(String),
    /// `/insights` runs its own model calls (`rust/insights.rs::generate`)
    /// instead of handing the aggregate to the main turn loop.
    Insights,
    Files,
    Cost,
    Doctor,
    /// Bare `/logs`: the read-only diagnostic log pane. The host snapshots
    /// `error_log`'s ring into it; there is no user input to validate, so it
    /// takes no argument.
    Logs,
    Agents,
    Memory,
    SessionMemory(String),
    Hooks,
    Config(String),
    Skills,
    Compact(String),
    Effort(String),
    Permissions,
    History(String),
    AddModel(String),
    RemoveModel(String),
    Tag(String),
    Rewind(String),
    Login,
    Quit,
    Clear,
    /// `/ide open`: the TUI mounts the multi-IDE selector; the text path
    /// (`main.rs`) still answers with the single/no-IDE sentences.
    IdeOpen,
    /// Bare `/ide`: connect the selected IDE's MCP server.
    Ide,
    /// `/mcp reconnect <NAME>`: the host tears down and reconnects the server.
    McpReconnect(String),
    /// `/mcp enable|disable [NAME|all]`: the config write plus the live
    /// disconnect/reconnect the interactive host owns.
    McpToggle {
        enabling: bool,
        target: Option<String>,
    },
    /// Bare `/mcp`: the read-only server menu in the TUI; print mode keeps the
    /// textual listing.
    McpMenu,
    Message(String),
    /// A local command failed before it could produce a prompt. Legacy's
    /// `processSlashCommand` catch returns the command input plus a user
    /// message carrying `<local-command-stderr>Error: {e}</local-command-stderr>`
    /// (`src/utils/processUserInput/processSlashCommand.tsx:747-758`), and the
    /// headless stream emits that user frame before the empty terminal
    /// `result`. The payload is the error text WITHOUT the tags; `main.rs`
    /// writes the frame. Today only `/security-review`'s `!` expansion failure
    /// reaches it (probed 2026-11-24, `.loop/parity-loop/probes/verify/slash/slash-068`).
    CommandStderr(String),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dispatch(input: &str, session_id: Option<&str>) -> Result<Action> {
    let project = std::env::current_dir()?;
    dispatch_in_with_plugins(input, session_id, &project, &[])
}

/// Build the state every wave command reads, so a handler never touches the
/// process environment for its own directories, session or credentials.
pub(crate) fn wave_state(session_id: Option<&str>) -> Result<crate::commands::SlashState> {
    let runtime_session = crate::commands::slash_session_id();
    let runtime_model = crate::commands::slash_model_override();
    let mut state = crate::commands::SlashState::resolve(
        &std::env::current_dir()?,
        session_id.or(runtime_session.as_deref()),
        runtime_model.as_deref(),
    )?;
    state.non_interactive = crate::commands::slash_non_interactive();
    // A test installs a throwaway configuration home so that dispatching a
    // writing or deleting command cannot touch the developer's real ~/.codeness.
    if let Some(home) = crate::commands::slash_config_home() {
        state = state.with_config_home(&home);
    }
    Ok(state)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn dispatch_in(input: &str, session_id: Option<&str>, project: &std::path::Path) -> Result<Action> {
    dispatch_in_with_plugins(input, session_id, project, &[])
}

/// Dispatch a slash action with explicit session-only plugin directories.
pub fn dispatch_with_plugins(
    input: &str,
    session_id: Option<&str>,
    plugin_dirs: &[std::path::PathBuf],
) -> Result<Action> {
    let project = std::env::current_dir()?;
    dispatch_in_with_plugins(input, session_id, &project, plugin_dirs)
}

fn dispatch_in_with_plugins(
    input: &str,
    session_id: Option<&str>,
    project: &std::path::Path,
    plugin_dirs: &[std::path::PathBuf],
) -> Result<Action> {
    let roots = crate::skills::skill_roots_tagged(project);
    dispatch_with_roots(input, session_id, project, plugin_dirs, &roots)
}

/// [`dispatch_in_with_plugins`] with the skill discovery roots supplied by the
/// caller. The roots are resolved once per dispatch and handed down, so the
/// `/` surface provably reads the same list the `Skill` tool reads.
fn dispatch_with_roots(
    input: &str,
    session_id: Option<&str>,
    project: &std::path::Path,
    plugin_dirs: &[std::path::PathBuf],
    roots: &[crate::skills::SkillRoot],
) -> Result<Action> {
    if !input.trim().starts_with('/') {
        return Ok(Action::NotSlash);
    }
    // // sends a literal slash-starting prompt rather than running a command.
    if let Some(literal) = input.trim().strip_prefix("//") {
        return Ok(Action::Prompt(format!("/{literal}")));
    }
    if input.trim() == "/?" {
        // `--disable-slash-commands` empties the advertised surface: a listing
        // that named commands would advertise exactly what the flag disabled.
        if crate::commands::slash_disable_slash_commands() {
            return Ok(Action::Message(
                "Available slash commands:\n  (none)".to_owned(),
            ));
        }
        return Ok(Action::Message(command_listing_with_plugins(
            project,
            plugin_dirs,
        )?));
    }
    let parsed = parse(input).ok_or_else(|| anyhow::anyhow!("unknown slash command"))?;
    // Only the TUI's own keyboard submit may issue a SetBypass request.
    if parsed.name == "bypass" {
        if crate::commands::slash_disable_slash_commands() {
            bail!("unknown slash command /bypass");
        }
        bail!(
            "/bypass requires a local interactive TUI; type /bypass on or /bypass off at the prompt"
        );
    }
    // The `(MCP)` marker belongs to the command name rather than the arguments:
    // legacy re-attaches it while parsing (`slashCommandParsing.ts:45-50`) and
    // `findCommand` then matches it against `userFacingName()` or the `mcp__`
    // `Command.name` (`commands.ts:696-706`). Resolution therefore happens on
    // the marker-inclusive name, while an MCP command typed by its wire name
    // still resolves through the same catalog entry.
    let prompt_source = command_registry::mcp_prompt_source();
    let requested = if parsed.is_mcp {
        format!("{}{MCP_COMMAND_MARKER}", parsed.name)
    } else {
        parsed.name.to_owned()
    };
    // `--disable-slash-commands` (`src/main.tsx:2627-2628`): the catalog is
    // empty, so `hasCommand` fails for every name. Legacy then runs its
    // unknown-skill path for a command-looking name
    // (`processSlashCommand.tsx:333-363`) and sends a non-command-looking one
    // to the model. The dynamic arm below already implements the second half
    // (an existing file path becomes a prompt, then unknown skill), so here
    // the flag only skips catalog resolution.
    let command = if crate::commands::slash_disable_slash_commands() {
        None
    } else {
        let roots: Vec<std::path::PathBuf> = roots
            .iter()
            .map(|root| root.path.clone())
            .collect();
        command_registry::lookup_in_with_plugins_from(project, &requested, plugin_dirs, &roots)
    };
    let Some(command) = command else {
        if parsed.is_mcp {
            // Legacy would fall through and send an unresolved `(MCP)` input to
            // the model as a plain prompt. This CLI deliberately never does
            // that, so report exactly why the marker resolved to nothing
            // instead of advertising a command that is not there.
            bail!(
                "/{requested} is unavailable: {}",
                mcp_resolution_prompt(prompt_source.as_deref())
            );
        }
        return dispatch_dynamic(input, &parsed, session_id, project, plugin_dirs, roots);
    };
    if command.is_mcp() {
        return dispatch_mcp_prompt(&command, prompt_source.as_deref(), parsed.arguments);
    }
    let availability = command.availability;
    if let Availability::Unavailable(reason) = availability {
        bail!("/{} is unavailable: {reason}", command.name);
    }
    // Project/plugin Markdown commands and skills are dynamic prompts. Route
    // them before built-in argument validation, preserving command arguments.
    if command.source != "builtin" {
        return dispatch_dynamic(input, &parsed, session_id, project, plugin_dirs, roots);
    }
    // Legacy has no argument gate: `processSlashCommand` hands the parsed
    // argument string to the handler unconditionally
    // (`src/utils/processUserInput/processSlashCommand.tsx:669` for `local`,
    // `:609-612` for `local-jsx`), so a handler that declares no argument
    // parameter drops what the user typed. Each built-in therefore declares
    // what it does with an argument in `command_registry::argument_policy`,
    // and only a command that declares `GateRefusal` is refused before its
    // handler runs.
    if !parsed.arguments.trim().is_empty()
        && command_registry::argument_policy(&command.name)
            == command_registry::ArgumentPolicy::GateRefusal
    {
        bail!(
            "/{} does not accept arguments in the Rust CLI",
            command.name
        );
    }
    match command.name.as_str() {
        "exit" => Ok(Action::Quit),
        "clear" => Ok(Action::Clear),
        "help" | "commands" => Ok(Action::Message(command_listing_with_plugins(
            project,
            plugin_dirs,
        )?)),
        "pwd" => Ok(Action::Message(
            std::env::current_dir()?.display().to_string(),
        )),
        "version" => Ok(Action::Message(format!(
            "CodeNess {}",
            env!("CARGO_PKG_VERSION")
        ))),
        "model" if parsed.arguments.trim().is_empty() => Ok(Action::Message(
            "Use `/model NAME` to switch the active model for this process.".into(),
        )),
        "model"
            if matches!(
                parsed.arguments.trim().to_ascii_lowercase().as_str(),
                "list"
                    | "show"
                    | "display"
                    | "current"
                    | "view"
                    | "get"
                    | "check"
                    | "describe"
                    | "info"
                    | "print"
                    | "version"
                    | "about"
                    | "status"
                    | "?"
            ) =>
        {
            let state = crate::commands::SlashState::resolve(
                project,
                session_id,
                crate::commands::slash_model_override().as_deref(),
            )?;
            Ok(Action::Message(crate::commands::model_info_text(&state)))
        }
        "model"
            if matches!(
                parsed.arguments.trim(),
                "help" | "-h" | "--help"
            ) =>
        {
            Ok(Action::Message(
                "Run /model to open the model selection menu, or /model [modelName] to set the model."
                    .into(),
            ))
        }
        "model" => Ok(Action::SetModel(parsed.arguments.trim().to_owned())),
        "resume" => Ok(Action::Resume(
            (!parsed.arguments.trim().is_empty()).then(|| parsed.arguments.trim().to_owned()),
        )),
        "branch" | "fork" => Ok(Action::Branch(parsed.arguments.trim().to_owned())),
        "export" => Ok(Action::Export(parsed.arguments.trim().to_owned())),
        "rename" => Ok(Action::Rename(parsed.arguments.trim().to_owned())),
        "copy" => Ok(Action::Copy(parsed.arguments.trim().to_owned())),
        "provider" => Ok(Action::Provider(parsed.arguments.trim().to_owned())),
        "status" => Ok(Action::Status),
        "release-notes" => Ok(Action::Message(
            command_registry::release_notes_text(project),
        )),
        "context" => Ok(Action::Context),
        "diff" => Ok(Action::Diff),
        "plan" => Ok(Action::Plan(parsed.arguments.trim().to_owned())),
        "files" => Ok(Action::Files),
        "init" => Ok(prompt_command(
            "init",
            parsed.arguments,
            crate::commands::init_prompt(),
        )),
        "review" => Ok(prompt_command(
            "review",
            parsed.arguments,
            &command_registry::review_prompt(parsed.arguments),
        )),
        "security-review" => match command_registry::security_review_prompt(&project) {
            Ok(prompt) => Ok(prompt_command(
                "security-review",
                parsed.arguments,
                &prompt,
            )),
            // Legacy prints the failure as a local-command-stderr user event and
            // returns an empty result at rc 0; it never aborts the process
            // (probed 2026-11-24, non-git cwd). `String(e)` on the JS Error
            // prepends its default name, so the frame text is `Error: {message}`.
            Err(error) => Ok(Action::CommandStderr(format!("Error: {error}"))),
        },
        "statusline" => Ok(prompt_command(
            "statusline",
            parsed.arguments,
            &command_registry::statusline_prompt(parsed.arguments),
        )),
        "init-verifiers" => Ok(prompt_command(
            "init-verifiers",
            parsed.arguments,
            command_registry::init_verifiers_prompt(),
        )),
        "output-style" => Ok(Action::Message(
            "/output-style has been deprecated. Use /config to change your output style, or set it in your settings file. Changes take effect on the next session.".into(),
        )),
        "skills" => Ok(Action::Skills),
        "compact" => Ok(Action::Compact(parsed.arguments.trim().to_owned())),
        "effort" => Ok(Action::Effort(parsed.arguments.trim().to_owned())),
        "permissions" | "allowed-tools" => Ok(Action::Permissions),
        "history" => Ok(Action::History(parsed.arguments.trim().to_owned())),
        "add-model" => Ok(Action::AddModel(parsed.arguments.trim().to_owned())),
        "remove-model" => Ok(Action::RemoveModel(parsed.arguments.trim().to_owned())),
        "tag" => Ok(Action::Tag(parsed.arguments.trim().to_owned())),
        "rewind" | "checkpoint" => Ok(Action::Rewind(parsed.arguments.trim().to_owned())),
        "login" => {
            // Legacy `isEnabled: () => !isEnvTruthy(process.env.DISABLE_LOGIN_COMMAND)`
            // (`src/commands/login/index.ts:11`): the gated command is neither
            // advertised nor invocable, so the refusal is a bail, not a message.
            if crate::commands::slash_runtime_env_truthy("DISABLE_LOGIN_COMMAND") {
                bail!("/login is unavailable: DISABLE_LOGIN_COMMAND is set")
            }
            Ok(Action::Login)
        }
        "logout" => Ok(Action::Message(crate::commands::logout_text()?)),
        "theme" => Ok(Action::Message(crate::commands::theme_text(
            parsed.arguments,
        )?)),
        "vim" => Ok(Action::Message(crate::commands::vim_text(
            parsed.arguments,
        )?)),
        "add-dir" => Ok(Action::Message(crate::commands::add_dir_text(
            parsed.arguments,
        )?)),
        "keybindings" => Ok(Action::Message(crate::commands::keybindings_text()?)),
        "terminal-setup" => Ok(Action::Message(crate::commands::terminal_setup_text(
            parsed.arguments,
        )?)),
        "upgrade" => Ok(Action::Message(crate::commands::upgrade_text(
            &wave_state(session_id)?,
        )?)),
        "feedback" => Ok(Action::Message(crate::commands::feedback_text(
            parsed.arguments,
        )?)),
        "ide" => {
            if parsed.arguments.trim().is_empty() {
                Ok(Action::Ide)
            } else if parsed.arguments.trim() == "open" {
                Ok(Action::IdeOpen)
            } else {
                Ok(Action::Message(crate::commands::ide_text(
                    parsed.arguments,
                )?))
            }
        }
        // Wave: commands that were declared in legacy and unreachable here.
        "advisor" => Ok(Action::Message(crate::commands::advisor_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        // `src/commands/remote-setup/index.ts` — registered as `web-setup`.
        "web-setup" => Ok(Action::Message(crate::commands::web_setup_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "color" => Ok(Action::Message(crate::commands::color_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "heapdump" => Ok(Action::Message(crate::commands::heapdump_text(
            &wave_state(session_id)?,
        )?)),
        "fuck" => {
            let state = wave_state(session_id)?;
            let outcome = crate::commands::wipe_local_state(&state)?;
            Ok(Action::Message(outcome.message))
        }
        "install-slack-app" => Ok(Action::Message(
            crate::commands::install_slack_app_text(&wave_state(session_id)?)?,
        )),
        "chrome" => Ok(Action::Message(crate::commands::chrome_text(
            &wave_state(session_id)?,
        )?)),
        // Only the canonical name reaches this match: `parsed.name` is what the
        // user typed and `command.name` comes from `DiscoveredCommand::builtin`,
        // which copies the spec's own `name` (`command_registry.rs:60`). So the
        // `ios`/`android` aliases never appear here — they are matched by
        // `lookup_in_with_plugins_from` and arrive as `parsed.name`, which is
        // exactly what `mobile_text` needs to pick the store.
        "mobile" => Ok(Action::Message(crate::commands::mobile_text(
            &wave_state(session_id)?,
            parsed.name,
            parsed.arguments,
        )?)),
        "model-selection" => Ok(Action::Message(
            crate::commands::model_selection_text(&wave_state(session_id)?, parsed.arguments)?,
        )),
        "reload-plugins" => Ok(Action::Message(crate::commands::reload_plugins_text(
            &wave_state(session_id)?,
        )?)),
        "pr-comments" => Ok(prompt_command(
            "pr-comments",
            parsed.arguments,
            &crate::commands::pr_comments_prompt(parsed.arguments),
        )),
        "voice" => Ok(Action::Message(crate::commands::voice_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "fast" => Ok(Action::Message(crate::commands::fast_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "extra-usage" => Ok(Action::Message(crate::commands::extra_usage_text(
            &wave_state(session_id)?,
        )?)),
        "agents-platform" => Ok(Action::Message(
            crate::commands::agents_platform_text(&wave_state(session_id)?)?,
        )),
        "privacy-settings" => Ok(Action::Message(
            crate::commands::privacy_settings_text(&wave_state(session_id)?, parsed.arguments)?,
        )),
        "remote-env" => Ok(Action::Message(crate::commands::remote_env_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "bridge-kick" => Ok(Action::Message(crate::commands::bridge_kick_text(
            parsed.arguments,
        )?)),
        "remote-control" => Ok(Action::Message(crate::commands::remote_control_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "ultrareview" => Ok(Action::Message(crate::commands::ultrareview_text(
            parsed.arguments,
        )?)),
        "thinkback-play" => Ok(Action::Message(crate::commands::thinkback_play_text(
            &wave_state(session_id)?,
        )?)),
        "think-back" => Ok(Action::Message(crate::commands::think_back_text()?)),
        "install-github-app" => Ok(Action::Message(
            crate::commands::install_github_app_text(&wave_state(session_id)?, parsed.arguments)?,
        )),
        "install" => Ok(Action::Message(crate::commands::install_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "desktop" => Ok(Action::Message(crate::commands::desktop_text(
            &wave_state(session_id)?,
        )?)),
        "passes" => Ok(Action::Message(crate::commands::passes_text(
            &wave_state(session_id)?,
        )?)),
        "rate-limit-options" => Ok(Action::Message(
            crate::commands::rate_limit_options_text(&wave_state(session_id)?)?,
        )),
        "brief" => Ok(Action::Message(crate::commands::brief_text(
            &wave_state(session_id)?,
        )?)),
        "btw" => {
            let state = wave_state(session_id)?;
            Ok(Action::Message(crate::commands::btw_text(
                &state,
                parsed.arguments,
                crate::commands::side_question_runner().as_deref(),
            )?))
        }
        "ultraplan" => {
            let state = wave_state(session_id)?;
            Ok(Action::Message(crate::commands::ultraplan_text(
                &state,
                parsed.arguments,
                &crate::commands::ultraplan_status(),
                crate::commands::ultraplan_launcher().as_deref(),
            )?))
        }
        "mcp" => {
            let argument = parsed.arguments.trim();
            if argument.is_empty() {
                return Ok(Action::McpMenu);
            }
            let reconnect = argument.strip_prefix("reconnect").filter(|rest| {
                rest.is_empty() || rest.starts_with(char::is_whitespace)
            });
            if let Some(rest) = reconnect {
                let name = rest.trim();
                if name.is_empty() {
                    bail!("usage: /mcp reconnect <NAME>");
                }
                Ok(Action::McpReconnect(name.to_owned()))
            } else if let Some((verb, rest)) = argument.split_once(char::is_whitespace) {
                if verb == "enable" || verb == "disable" {
                    let target = rest.trim();
                    Ok(Action::McpToggle {
                        enabling: verb == "enable",
                        target: (!target.is_empty() && target != "all").then(|| target.to_owned()),
                    })
                } else {
                    Ok(Action::Message(crate::commands::mcp_slash_text(
                        parsed.arguments,
                    )?))
                }
            } else if argument == "enable" || argument == "disable" {
                Ok(Action::McpToggle {
                    enabling: argument == "enable",
                    target: None,
                })
            } else {
                Ok(Action::Message(crate::commands::mcp_slash_text(
                    parsed.arguments,
                )?))
            }
        }
        "plugin" => Ok(Action::Message(crate::commands::plugin_slash_text(
            parsed.arguments,
        )?)),
        "tasks" => Ok(Action::Message(crate::commands::tasks_text(
            parsed.arguments,
        )?)),
        // `/cost` reports the live session's counts, so it is handled where the
        // live `SessionState` exists (`Action::Cost` in `main.rs`), not resolved
        // here against the newest record on disk.
        "cost" => Ok(Action::Cost),
        "stats" => Ok(Action::Message(crate::commands::stats_text(&project)?)),
        // Legacy's command is declared `type: 'prompt'` (`insights.ts:3040`),
        // but its handler already performs every model call itself
        // (`:2814-3014`) and only asks the model to relay the `<message>`. This
        // dispatch runs those calls directly (`rust/insights.rs::generate`), so
        // `/insights` produces the same report without a second, tool-enabled
        // turn. Legacy's `--homespaces` flag is ant-only and ignored by the
        // external build, so arguments are accepted and ignored here too.
        "insights" => Ok(Action::Insights),
        "usage" => Ok(Action::Message(crate::commands::usage_text(
            &wave_state(session_id)?,
        )?)),
        "commit" => {
            let state = wave_state(session_id)?;
            let body = crate::commands::commit_prompt(&project, state.model_override.as_deref())?;
            Ok(prompt_command("commit", parsed.arguments, &body))
        }
        "commit-push-pr" => {
            let state = wave_state(session_id)?;
            let body = crate::commands::commit_push_pr_prompt(
                &project,
                parsed.arguments,
                state.model_override.as_deref(),
            )?;
            Ok(prompt_command("commit-push-pr", parsed.arguments, &body))
        }
        "doctor" => Ok(Action::Doctor),
        // `/logs` opens the TUI's read-only diagnostic pane. Print mode cannot
        // mount a pane, so the command only exists in the interactive surface
        // (the listing advertises it, the textual path answers with its rows).
        "logs" => Ok(Action::Logs),
        // `/sandbox` reports or persists sandbox settings through
        // `rust/sandbox.rs`; on this host the platform gate decides what it
        // prints (legacy src/commands/sandbox-toggle/sandbox-toggle.tsx:14-20).
        "sandbox" => Ok(Action::Message(crate::commands::sandbox_text(
            &wave_state(session_id)?,
            parsed.arguments,
        )?)),
        "agents" => Ok(Action::Agents),
        "memory" if parsed.arguments.trim().is_empty() => Ok(Action::Memory),
        "memory" => Ok(Action::SessionMemory(parsed.arguments.trim().to_owned())),
        "hooks" => Ok(Action::Hooks),
        "config" => Ok(Action::Config(parsed.arguments.trim().to_owned())),
        "session" => Ok(Action::Message(match session_id {
            Some(id) => format!("Rust session: {id}"),
            None => "Rust session persistence is disabled.".into(),
        })),
        _ => bail!("/{} is unavailable: no Rust handler", command.name),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn command_listing(project: &std::path::Path) -> Result<String> {
    command_listing_with_plugins(project, &[])
}

fn command_listing_with_plugins(
    project: &std::path::Path,
    plugin_dirs: &[std::path::PathBuf],
) -> Result<String> {
    let context = command_registry::CommandContext::current();
    let catalog = command_registry::catalog_with_plugins(project, plugin_dirs);
    let mut lines = vec!["Available slash commands:".to_owned()];
    for command in catalog {
        // Legacy's `/help` drops the `isHidden` commands from both of its
        // sections (`src/components/HelpV2/HelpV2.tsx:60,69`), and this listing
        // is that surface's text counterpart, so it drops them too. The catalog
        // itself stays complete: it is also the SDK `slash_commands` wire list,
        // which legacy filters on `userInvocable` and NOT on `isHidden`
        // (`src/utils/messages/systemInit.ts:70-72`).
        if command.source == "builtin" && context.is_hidden(&command.name) {
            continue;
        }
        let status = match command.availability {
            Availability::Ready => String::new(),
            Availability::Unavailable(reason) => format!(" [unavailable: {reason}]"),
        };
        let aliases = if command.aliases.is_empty() {
            String::new()
        } else {
            format!(
                " (aliases: {})",
                command
                    .aliases
                    .iter()
                    .map(|alias| format!("/{alias}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        let source = if command.source == "builtin" {
            "builtin".to_owned()
        } else {
            command.source
        };
        lines.push(format!(
            "  /{} — {}{status}{aliases} ({source})",
            command.name, command.description
        ));
    }
    if lines.len() == 1 {
        lines.push("  (none)".into());
    }
    Ok(lines.join("\n"))
}

/// `registerSkillHooks(...)` at prompt-command dispatch
/// (`processSlashCommand.tsx:871-878`).
///
/// Legacy registers a `prompt`-type command's own `hooks:` frontmatter block
/// where `command.hooks` becomes known — at dispatch — scoped to the invoking
/// session, with `command.skillRoot` forwarded so the executor can expose
/// `CLAUDE_PLUGIN_ROOT`. Every skill this module returns through
/// [`Action::Skill`] is exactly that shape ([`crate::skills::SkillInvocation`]
/// carries both the parsed document and the root), so both are forwarded.
///
/// The registration goes through [`crate::hooks::register_session_hooks`], the
/// single production entry point, with
/// [`crate::hooks::FrontmatterHookSource::skill`] supplying the session scope,
/// the skill root and `is_agent = false`. A block that does not parse registers
/// nothing and never fails the invocation: legacy logs the parse error and keeps
/// the command (`registerSkillHooks.ts:28-35`), the same "drop the block, keep
/// the skill" rule [`crate::skills::load_document`] already applies at load.
///
/// The entries are written into the process-level store
/// ([`crate::hooks::with_session_hooks`], legacy's `AppState.sessionHooks`,
/// `src/state/AppStateStore.ts:231`) rather than into a container this call
/// owns: a store built per call is dropped when the call returns, so the hook
/// set `execute*Hooks` reads would never see the registration.
pub fn register_skill_session_hooks(
    session_id: &str,
    invocation: &crate::skills::SkillInvocation,
) -> crate::hooks::SessionHookRegistration {
    let Some(value) = invocation.hooks.as_ref() else {
        return crate::hooks::SessionHookRegistration::default();
    };
    let Ok(matchers) = crate::hooks::frontmatter_matchers(value) else {
        return crate::hooks::SessionHookRegistration::default();
    };
    let skill_root = invocation
        .skill_root
        .as_ref()
        .map(|root| root.to_string_lossy().into_owned());
    // The store is the process-level one (`crate::hooks::with_session_hooks`,
    // legacy's `AppState.sessionHooks`), so the entries outlive this dispatch:
    // the container is not this call's to drop.
    crate::hooks::with_session_hooks(|store| {
        crate::hooks::register_session_hooks(
            store,
            None,
            Some(&crate::hooks::FrontmatterHookSource::skill(
                session_id,
                &matchers,
                skill_root.as_deref(),
            )),
        )
    })
}

fn dispatch_dynamic(
    input: &str,
    parsed: &Parsed<'_>,
    session_id: Option<&str>,
    project: &std::path::Path,
    plugin_dirs: &[std::path::PathBuf],
    roots: &[crate::skills::SkillRoot],
) -> Result<Action> {
    // An existing absolute file path is valid model input, even with spaces.
    // This is the one fall-through legacy keeps under `--disable-slash-commands`
    // (`processSlashCommand.tsx:333-363`: the unknown-skill branch still sends
    // a non-command-looking input to the model), so it runs before the gate.
    if std::path::Path::new(input.trim()).is_file() {
        return Ok(Action::Prompt(input.trim().to_owned()));
    }
    // `--disable-slash-commands` empties the dynamic surface too: no Markdown
    // command expansion, no disk skill, no plugin skill (`main.tsx:2627-2628`).
    // Every command-looking name lands on the unknown-skill refusal below.
    if crate::commands::slash_disable_slash_commands() {
        bail!("unknown slash command /{}", parsed.name);
    }
    if let Some(expanded) = command_registry::expand_command_with_plugins(
        project,
        parsed.name,
        parsed.arguments,
        plugin_dirs,
        session_id,
    )? {
        // A Markdown/plugin command is a prompt-type command in legacy, so it
        // carries the same breadcrumb (`processSlashCommand.tsx:892-901`).
        return Ok(prompt_command(parsed.name, parsed.arguments, &expanded));
    }
    // Bundled skills (`update-config`, `simplify`, ...) ship in the binary
    // rather than on disk, so `discover_tagged(roots)` never sees them. They are
    // prompt commands with the same breadcrumb and hook registration as the
    // disk-skill arm below.
    if let Some(_skill) =
        crate::skills::bundled_skill(parsed.name).filter(|skill| skill.user_invocable)
    {
        let mut invocation = crate::skills::invoke_bundled(parsed.name, parsed.arguments)?;
        if let Some(session_id) = session_id {
            invocation.prompt = invocation
                .prompt
                .replace("${CLAUDE_SESSION_ID}", session_id);
        }
        let shell = match invocation.shell {
            Some(crate::hooks::HookShell::PowerShell) => {
                crate::prompt_shell::PromptShell::PowerShell
            }
            _ => crate::prompt_shell::PromptShell::Bash,
        };
        invocation.prompt = crate::prompt_shell::expand_skill_shell_blocks_with(
            &invocation.prompt,
            &invocation.allowed_tools,
            project,
            shell,
            crate::tools::powershell_tool_enabled_from_process(),
            invocation.source,
            crate::skills::skill_shell_allowed,
        )
        .map_err(|error| anyhow::anyhow!(error.message))?;
        if let Some(session_id) = session_id {
            register_skill_session_hooks(session_id, &invocation);
        }
        return Ok(Action::Skill(invocation));
    }
    if crate::skills::discover_tagged(roots)
        .iter()
        .any(|skill| skill.metadata.name == parsed.name && skill.metadata.user_invocable)
    {
        let mut invocation =
            crate::skills::invoke_tagged(roots, parsed.name, parsed.arguments)?;
        if let Some(session_id) = session_id {
            invocation.prompt = invocation
                .prompt
                .replace("${CLAUDE_SESSION_ID}", session_id);
        }
        let shell = match invocation.shell {
            Some(crate::hooks::HookShell::PowerShell) => {
                crate::prompt_shell::PromptShell::PowerShell
            }
            _ => crate::prompt_shell::PromptShell::Bash,
        };
        invocation.prompt = crate::prompt_shell::expand_skill_shell_blocks_with(
            &invocation.prompt,
            &invocation.allowed_tools,
            project,
            shell,
            crate::tools::powershell_tool_enabled_from_process(),
            invocation.source,
            crate::skills::skill_shell_allowed,
        )
        .map_err(|error| anyhow::anyhow!(error.message))?;
        // `processSlashCommand.tsx:871-878`, the disk-skill arm of the same
        // registration; see the plugin arm below for where the store lives.
        if let Some(session_id) = session_id {
            register_skill_session_hooks(session_id, &invocation);
        }
        return Ok(Action::Skill(invocation));
    }
    let mut directories = vec![
        project.join(".codeness/plugins"),
        project.join(".claude/plugins"),
    ];
    let existing_directories = directories.clone();
    directories.extend(
        plugin_dirs
            .iter()
            .filter(|directory| {
                !existing_directories
                    .iter()
                    .any(|existing| existing == *directory)
            })
            .cloned(),
    );
    for plugin in crate::plugins::discover(&directories).plugins {
        if let Some(name) = parsed.name.strip_prefix(&format!("{}:", plugin.name)) {
            let mut invocation =
                crate::plugins::invoke_plugin_skill(&plugin, name, parsed.arguments)?;
            if let Some(session_id) = session_id {
                invocation.prompt = invocation
                    .prompt
                    .replace("${CLAUDE_SESSION_ID}", session_id);
            }
            let shell = match invocation.shell {
                Some(crate::hooks::HookShell::PowerShell) => {
                    crate::prompt_shell::PromptShell::PowerShell
                }
                _ => crate::prompt_shell::PromptShell::Bash,
            };
            invocation.prompt = crate::prompt_shell::expand_skill_shell_blocks_with(
                &invocation.prompt,
                &invocation.allowed_tools,
                project,
                shell,
                crate::tools::powershell_tool_enabled_from_process(),
                invocation.source,
                crate::skills::skill_shell_allowed,
            )
            .map_err(|error| anyhow::anyhow!(error.message))?;
            // `processSlashCommand.tsx:871-878`: the invocation registers its own
            // `hooks:` block as session hooks, skill root included, before its
            // prompt reaches the model. The store is the process-level one
            // (`hooks::with_session_hooks`), so the entries outlive this dispatch
            // and reach the hook runner; the document also rides on
            // `Action::Skill` for the host's live set.
            if let Some(session_id) = session_id {
                register_skill_session_hooks(session_id, &invocation);
            }
            return Ok(Action::Skill(invocation));
        }
    }
    bail!("unknown slash command /{}", parsed.name)
}

/// Explain why a `(MCP)` slash command resolved to nothing.
///
/// Legacy lets an unresolved `(MCP)` input fall through to the model as a plain
/// prompt; this CLI deliberately never does, so the refusal carries the real
/// reason. The seam yields exactly two honest ones: no MCP layer has published
/// any prompt at all, and an MCP layer that publishes prompts, none of which
/// goes by this name.
fn mcp_resolution_prompt(source: Option<&dyn command_registry::McpPromptSource>) -> String {
    let Some(source) = source else {
        return "no MCP client is connected, so no prompt commands are advertised".to_owned();
    };
    if source.prompt_commands().is_empty() {
        "the connected MCP servers advertise no prompt".to_owned()
    } else {
        "no connected MCP server advertises a prompt with this name".to_owned()
    }
}

/// Run an MCP prompt command: ask the source that advertised it for content and
/// dispatch that content as the model input.
///
/// Legacy turns each `prompts/list` entry into a `type: 'prompt'` command whose
/// `getPromptForCommand(args)` (`src/services/mcp/client.ts:2067-2088`) zips the
/// argument words onto the declared `argNames`, fetches the prompt, and returns
/// the messages' transformed content blocks; `processSlashCommand.tsx:869-912`
/// then sends precisely that content as the user message. `Action::Prompt` is
/// the variant every other prompt-expanding command already takes (see
/// `dispatch_dynamic` and `command_registry::expand_skill`), so the fetched text
/// reaches the model through the same path rather than a new one.
///
/// Argument mapping is legacy's, unchanged and unvalidated: the raw argument
/// string is handed to the source, which zips it positionally onto the declared
/// names (`command_registry::McpPromptCommand::argument_pairs`, mirroring
/// `zipObject(argNames, args.split(' '))`), so a missing word becomes `null` and
/// an extra word is dropped. A prompt that declares no arguments takes none.
fn dispatch_mcp_prompt(
    command: &command_registry::DiscoveredCommand,
    source: Option<&dyn command_registry::McpPromptSource>,
    arguments: &str,
) -> Result<Action> {
    let Some(source) = source else {
        // Reachable only if the source was uninstalled between listing and
        // dispatch; the refusal stays as specific as the lookup's.
        bail!(
            "/{} is unavailable: {}",
            command.name,
            mcp_resolution_prompt(None)
        );
    };
    // The advertised entry is re-read from the source instead of rebuilt from
    // the catalog name, because it holds the declared argument names the words
    // are zipped onto. One that is no longer advertised cannot be fetched.
    let Some(prompt) = source.prompt_commands().into_iter().find(|prompt| {
        prompt.slash_name() == command.name
            || prompt.name == command.name
            || command
                .aliases
                .iter()
                .any(|alias| *alias == prompt.slash_name() || *alias == prompt.name)
    }) else {
        bail!(
            "/{} is unavailable: {}",
            command.name,
            mcp_resolution_prompt(Some(source))
        );
    };
    let blocks = source.fetch_prompt(&prompt, arguments).map_err(|error| {
        anyhow::anyhow!(
            "/{} is unavailable: fetching the prompt failed: {error}",
            command.name
        )
    })?;
    // Text blocks become prompt sections, joined the way legacy joins the text
    // blocks it records for a skill invocation. Anything the text path cannot
    // carry (an image, a resource) is named rather than silently dropped, so a
    // short prompt is never mistaken for the whole one.
    let mut sections: Vec<String> = Vec::with_capacity(blocks.len());
    for block in &blocks {
        let kind = block
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown");
        match block.get("text").and_then(|value| value.as_str()) {
            Some(text) if kind == "text" => sections.push(text.to_owned()),
            _ => sections.push(format!(
                "[{kind} content from {} omitted: this slash command sends text]",
                prompt.server
            )),
        }
    }
    if sections.is_empty() {
        bail!(
            "/{} is unavailable: the MCP server returned no prompt content",
            command.name
        );
    }
    Ok(Action::Prompt(sections.join("\n\n")))
}

#[cfg(test)]
mod context_search_dispatch_tests {
    use super::*;

    fn install_disabled(disabled: bool) -> crate::commands::SlashRuntime {
        crate::commands::install_slash_runtime(crate::commands::SlashRuntime {
            disable_slash_commands: disabled,
            ..crate::commands::SlashRuntime::default()
        })
    }

    #[test]
    fn context_search_is_a_regular_command_when_enabled_and_absent_when_disabled() {
        let project = tempfile::tempdir().unwrap();
        let name = crate::output::HEADLESS_CONTEXT_SEARCH_COMMAND;

        let enabled_catalog =
            command_registry::slash_surface_catalog_with_plugins(project.path(), &[], false);
        let entry = enabled_catalog
            .iter()
            .find(|command| command.name == name)
            .expect("context-search should be in the enabled regular command catalog");
        assert_eq!(entry.source, "builtin");
        assert_eq!(entry.kind, crate::commands::CommandType::Local);
        assert_eq!(
            entry.availability,
            Availability::Unavailable("command handler is not implemented")
        );
        assert!(!crate::output::HEADLESS_BUNDLED_SKILLS.contains(&name));
        assert!(crate::output::HEADLESS_BUNDLED_SKILLS.contains(&"debug"));

        let previous = install_disabled(false);
        let enabled_dispatch =
            dispatch_with_roots("/context-search", None, project.path(), &[], &[]);
        crate::commands::install_slash_runtime(previous);
        let enabled_error = enabled_dispatch.expect_err("unimplemented regular command");
        assert_eq!(
            enabled_error.to_string(),
            "/context-search is unavailable: command handler is not implemented"
        );

        let disabled_catalog =
            command_registry::slash_surface_catalog_with_plugins(project.path(), &[], true);
        assert!(!disabled_catalog.iter().any(|command| command.name == name));

        let previous = install_disabled(true);
        let disabled_dispatch =
            dispatch_with_roots("/context-search", None, project.path(), &[], &[]);
        crate::commands::install_slash_runtime(previous);
        assert_eq!(
            disabled_dispatch.unwrap_err().to_string(),
            "unknown slash command /context-search"
        );
    }
}










































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 













































































































































































 
