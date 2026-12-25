use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};

use crate::cli_args::{InputFormat, Options, OutputFormat};

/// Validation failure whose Display text is the exact user-visible message.
/// `main()` prints it as `Error: {text}` and exits 1, matching the legacy
/// validation sites (`src/main.tsx:1824-1865`) rather than the generic
/// `codeness:` prefix used for runtime errors.
///
/// `red` records whether legacy writes this refusal through `chalk.red`
/// (`src/main.tsx:441,467,1298,1304,1318,1344,1352,1361,1373,1382`) instead of
/// plain `console.error`/`writeToStderr` (`src/main.tsx:1824-1865`,
/// `src/cli/print.ts:779-793`). `main()` owns the SGR decision because this
/// module stays terminal-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    message: String,
    red: bool,
}

impl ValidationError {
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            red: false,
        }
    }

    pub fn red(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            red: true,
        }
    }

    pub fn is_red(&self) -> bool {
        self.red
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationError {}

/// A tmux refusal legacy writes through `chalk.red` (`src/main.tsx:1176-1186`).
///
/// Kept separate from [`ValidationError`] because legacy's other validation
/// sites use plain `console.error`, so colouring every validation failure would
/// add SGR where the spec has none. `main()` decides the SGR by
/// [`crate::tty::colour::level`], matching chalk's level>0 rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxRefusal(pub String);

impl std::fmt::Display for TmuxRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TmuxRefusal {}

fn invalid(message: impl Into<String>) -> ValidationError {
    ValidationError::plain(message)
}

pub(crate) fn validate_without_session_store(options: &Options) -> Result<(), ValidationError> {
    for (used, name) in [
        (options.resume.is_some(), "--resume"),
        (options.continue_session, "--continue"),
        (options.fork_session, "--fork-session"),
        (options.session_id.is_some(), "--session-id"),
        (options.rewind_to.is_some(), "--rewind-to"),
    ] {
        if used {
            return Err(invalid(format!("{name} requires session persistence")));
        }
    }
    Ok(())
}

/// The reserved name declared by an `--mcp-config` document, ignoring `sdk`
/// entries because legacy exempts hosts that own their own server naming
/// (`src/main.tsx:1476-1497`).
fn reserved_mcp_server_name(document: &serde_json::Value) -> Option<&'static str> {
    let servers = document.get("mcpServers")?.as_object()?;
    for (name, config) in servers {
        if config.get("type").and_then(serde_json::Value::as_str) == Some("sdk") {
            continue;
        }
        if crate::chrome::is_claude_in_chrome_mcp_server(name) {
            return Some("claude-in-chrome");
        }
    }
    None
}

/// Legacy refuses a `--mcp-config` document that declares a reserved name,
/// printing `Error: Invalid MCP configuration: "…" is a reserved MCP name.`
/// and exiting 1. Unreadable/malformed documents are left to the loader, which
/// reports them with its own message.
fn validate_mcp_config_reserved_names(options: &Options) -> Result<(), ValidationError> {
    for item in &options.mcp_config {
        // Resolve the item exactly the way the loader will (`mcp_config_item_document`
        // implements legacy's JSON-first, truthiness-gated rule). Reading it as a PATH
        // only — which this did — meant the inline form
        // `--mcp-config '{"mcpServers":{"claude-in-chrome":{…}}}'` never reached the
        // reserved-name check at all, so the fatal message legacy emits
        // (`Error: Invalid MCP configuration: "claude-in-chrome" is a reserved MCP name.`)
        // was missing for inline documents while the same content in a FILE produced it.
        // Measured before this fix: the inline form fell through to provider auth with no
        // error. The consequence was contained — `mcp.rs` still drops the entry, so
        // nothing was spawned — but a missing fatal message is still a divergence.
        let Ok(document) = crate::mcp::mcp_config_item_document(item) else {
            continue;
        };
        if let Some(name) = reserved_mcp_server_name(&document) {
            return Err(invalid(format!(
                "Invalid MCP configuration: \"{name}\" is a reserved MCP name."
            )));
        }
    }
    Ok(())
}

/// Checks CLI relationships that do not require configuration or a provider.
pub fn validate(options: &Options) -> Result<(), ValidationError> {
    // A dispatched service command never enters legacy's default action, so the
    // session-scoped rules below (stream-json pairing, partial-message gates,
    // session persistence, add-dir existence, rewind/continue/fork/session-id
    // relationships, system-prompt file reads) do not run for it. What DOES run
    // is legacy's `preAction` hook (`src/main.tsx:913-973`): `init()` reads
    // `--settings`, and the hook wires `--plugin-dir` into `getInlinePlugins()`.
    // Measured with bun; see `validate_service_command`.
    if options.command.is_some() {
        return validate_service_command(options);
    }
    validate_mcp_config_reserved_names(options)?;
    if let Some(effort) = options.effort.as_deref()
        && crate::cli_args::cli_effort_level(effort).is_none()
    {
        return Err(invalid(
            "--effort must be low, medium, high, max, none, or auto",
        ));
    }
    if let Some(provider) = options.provider.as_deref() {
        if crate::api::ProviderKind::from_name(provider).is_none() {
            return Err(invalid(
                "--provider must be anthropic, openai, openai-responses, gemini, bedrock, or vertex",
            ));
        }
    }
    if options.max_turns == Some(0) {
        return Err(invalid("--max-turns must be greater than zero"));
    }
    if let Some(thinking) = options.thinking.as_deref()
        && !matches!(thinking, "enabled" | "adaptive" | "disabled")
    {
        return Err(invalid("--thinking must be enabled, adaptive, or disabled"));
    }
    if options.input_format == InputFormat::StreamJson
        && options.output_format != OutputFormat::StreamJson
    {
        // `src/main.tsx:1829-1833` -- verbatim, including the single-dash
        // `output-format=` spelling.
        return Err(invalid(
            "--input-format=stream-json requires output-format=stream-json.",
        ));
    }
    if options.include_partial_messages
        && (options.output_format != OutputFormat::StreamJson
            || (!options.print && options.input_format != InputFormat::StreamJson))
    {
        // `src/main.tsx:1853-1859` -- verbatim.
        return Err(invalid(
            "--include-partial-messages requires --print and --output-format=stream-json.",
        ));
    }
    // `--include-hook-events` is NOT gated on output format, unlike its
    // sibling `--include-partial-messages` above. Legacy declares it with the
    // help text "(only works with --output-format=stream-json)"
    // (`src/main.tsx:982`) and then never validates it: the single consumer is
    // `main.tsx:1237` (`if (includeHookEvents || …) setAllHookEventsEnabled
    // (true)`), and `grep -rn "include-hook-events requires" src/` → 0 hits.
    // The sibling IS validated, at `main.tsx:1853-1859`. Help text is advisory
    // here; the absence of a throw is the contract.
    //
    // Measured with this gate removed (lane r55-cli-flags,
    // `.lane/hook-event-probe.txt`): `-p --include-hook-events` exits rc 0 in
    // both `text` and `--output-format json`, printing the ordinary answer /
    // result envelope. So the flag outside stream-json is inert-but-accepted,
    // which is legacy's behaviour. NOT claimed: that the json envelope is
    // byte-identical with and without the flag — that capture truncates both
    // JSON bodies mid-object, so only rc and the leading fields are evidence
    // there. The two `--output-format stream-json --verbose` cases timed out
    // (rc 124) and were never compared at all.
    //
    // An earlier version of this function rejected the combination, which was a
    // false rejection the spec does not make.

    if options.replay_user_messages
        && (options.input_format != InputFormat::StreamJson
            || options.output_format != OutputFormat::StreamJson)
    {
        // `src/main.tsx:1844-1851` -- verbatim.
        return Err(invalid(
            "--replay-user-messages requires both --input-format=stream-json and --output-format=stream-json.",
        ));
    }
    no_session_persistence_error(options, std::io::stdout().is_terminal())?;
    // Ordered after the `main.tsx` rules on purpose: legacy runs those at
    // `:1824-1865` and reaches this one only later, inside the print flow
    // (`src/cli/print.ts:787-793`), which `src/main.tsx:3889-3891` enters when
    // argv carries `-p`/`--print` (and it is not a `cc://` URL, which is
    // rewritten to `open` before that check). So a stream-json run WITHOUT
    // `--print` is not gated here either -- which is also why the streaming
    // input fixtures, none of which pass `--print`, keep working.
    if options.print && options.output_format == OutputFormat::StreamJson && !options.verbose {
        // `src/cli/print.ts:787-793` -- verbatim, and legacy writes it to
        // stderr then shuts down with code 1, which is what `main()` does for a
        // `ValidationError`.
        //
        // WHEN `--sdk-url` IS PORTED, THIS RULE MUST BE REVISITED. Legacy
        // auto-enables verbose for an SDK URL (`src/main.tsx:1242-1257`, inside
        // `if (sdkUrl)`: "Auto-enable verbose mode unless explicitly disabled or
        // already set"), so print.ts never sees `verbose` falsy on that path and
        // the SDK never trips this check. `cli_args.rs` has no `sdk-url` option
        // today, so the combination is unreachable and the rule cannot misfire
        // -- but adding the flag without extending this condition would create a
        // rejection legacy does not have.
        return Err(invalid(
            "When using --print, --output-format=stream-json requires --verbose",
        ));
    }
    if options.system_prompt.is_some() && options.system_prompt_file.is_some() {
        return Err(ValidationError::red(
            "Cannot use both --system-prompt and --system-prompt-file. Please use only one.",
        ));
    }
    if options.append_system_prompt.is_some() && options.append_system_prompt_file.is_some() {
        return Err(ValidationError::red(
            "Cannot use both --append-system-prompt and --append-system-prompt-file. Please use only one.",
        ));
    }
    if options.migrate_session.is_some() {
        if options.print
            || !options.prompt.is_empty()
            || options.command.is_some()
            || options.system_prompt.is_some()
            || options.system_prompt_file.is_some()
            || options.append_system_prompt.is_some()
            || options.append_system_prompt_file.is_some()
            || !options.mcp_config.is_empty()
            || !options.plugin_dir.is_empty()
            || options.hooks_config.is_some()
            || !options.tools.is_empty()
            || !options.allowed_tools.is_empty()
            || !options.disallowed_tools.is_empty()
            || options.permission_mode.is_some()
            || options.json_schema.is_some()
            || options.api_format.is_some()
            || options.provider.is_some()
            || options.base_url.is_some()
            || options.model.is_some()
            || options.max_tokens.is_some()
            || options.worktree.is_some()
            || options.tmux
            || options.include_partial_messages
            || options.include_hook_events
            || options.input_format != InputFormat::Text
            || options.output_format != OutputFormat::Text
        {
            return Err(invalid(
                "--migrate-session is a standalone operation; model and tool flags are not applied",
            ));
        }
        for (used, name) in [
            (options.no_session_persistence, "--no-session-persistence"),
            (options.resume.is_some(), "--resume"),
            (options.continue_session, "--continue"),
            (options.fork_session, "--fork-session"),
            (options.rewind_to.is_some(), "--rewind-to"),
        ] {
            if used {
                return Err(invalid(format!(
                    "{name} cannot be combined with --migrate-session"
                )));
            }
        }
    }
    if options.no_session_persistence {
        validate_without_session_store(options)?;
    }
    // Legacy declares `--fork-session` as a plain boolean with no dependency
    // check (`src/main.tsx:982`), so `--fork-session -p hi` parses and proceeds
    // into the session (measured, cli-039). An upfront
    // `--fork-session requires --resume or --continue` refusal is a Rust-only
    // addition and was removed.
    if options.rewind_to.is_some() && options.resume.is_none() && !options.continue_session {
        return Err(invalid("--rewind-to requires --resume or --continue"));
    }
    if options.rewind_to.is_some() && options.fork_session {
        return Err(invalid(
            "--rewind-to and --fork-session cannot be combined: choose which history to modify",
        ));
    }
    for directory in &options.add_dir {
        if !directory.is_dir() {
            return Err(invalid(format!(
                "--add-dir must point to an existing directory: {}",
                directory.display()
            )));
        }
    }
    // `--chrome` / `--no-chrome` (`src/main.tsx:1012`) both graduate here.
    // `main.rs::resolve_chrome_startup` is the startup reader of the same pair:
    // it evaluates `shouldEnableClaudeInChrome` (which honours `--no-chrome` as
    // a veto of the explicit arm), the claude.ai subscriber check, and
    // `shouldAutoEnableClaudeInChrome`, then runs the r136 setup and threads its
    // entry, tool grants and prompt into the session. The slash surface keeps
    // `SlashState.chrome_flag` for `/chrome` and the swarm forwarders.
    //
    // `--no-chrome` deliberately does NOT veto the auto-enable arm: legacy's
    // `shouldAutoEnableClaudeInChrome` never reads the flag override, and
    // `main.tsx:1538` computes auto-enable from `!enableClaudeInChrome`. The
    // startup hook reproduces that order rather than inventing a stronger veto.
    let _chrome_flags_are_honored_by_the_startup_hook = options.chrome || options.no_chrome;
    // Reject options without an actual executable path before provider setup.
    for (used, name) in [
        (options.bg, "--bg"),
        (options.background, "--background"),
        // `--remote` is NOT in this table: legacy declares it as an option with
        // an optional description (`src/main.tsx:1269,3361,3415`), and the
        // remote-create path in `main.rs` is its implementation.
        (options.daemon_worker, "--daemon-worker"),
        (options.update, "--update"),
        (options.upgrade, "--upgrade"),
        (options.tmux, "--tmux"),
    ] {
        if used {
            return Err(invalid(format!("{name} is unavailable in the Rust CLI")));
        }
    }
    if options.continue_session && options.resume.is_some() {
        return Err(invalid("--continue and --resume cannot be combined"));
    }
    let local_resume = options.resume.is_some() || options.continue_session;
    // Teleport replaces the open transcript. Even a fork would mix local
    // session metadata with remote history. A fresh --session-id is a destination.
    if options.teleport.is_some() && local_resume {
        return Err(invalid(
            "--teleport cannot be combined with --resume or --continue",
        ));
    }
    if options.session_id.is_some() && local_resume && !options.fork_session {
        return Err(invalid(
            "--session-id with --resume or --continue requires --fork-session",
        ));
    }
    validate_system_prompt_files(options)?;
    validate_settings_source(options.settings.as_deref())
}

#[cfg(test)]
mod session_source_tests {
    use super::{Options, ValidationError, validate};

    const DESTINATION: &str = "40000000-0000-4000-8000-000000000001";

    fn validate_args(args: &[&str]) -> Result<(), ValidationError> {
        let argv = std::iter::once("codeness").chain(args.iter().copied());
        validate(&Options::try_parse_from(argv).unwrap())
    }

    #[test]
    fn teleport_rejects_local_history_even_when_forking() {
        let cases: &[&[&str]] = &[
            &["--teleport", "remote-id", "--resume", "local-id"],
            &["-r", "--teleport=remote-id"],
            &["--teleport", "remote-id", "-c"],
            &["--continue", "--teleport", "--fork-session"],
            &[
                "--teleport=remote-id",
                "--resume=local-id",
                "--fork-session",
                "--session-id",
                DESTINATION,
            ],
        ];
        for args in cases {
            assert_eq!(
                validate_args(args),
                Err(ValidationError::plain(
                    "--teleport cannot be combined with --resume or --continue"
                )),
                "{args:?}"
            );
        }
    }

    #[test]
    fn single_history_source_allows_a_fresh_destination() {
        let cases: &[&[&str]] = &[
            &["--teleport", "remote-id"],
            &["--teleport", "remote-id", "--session-id", DESTINATION],
            &["--teleport", "remote-id", "--fork-session"],
            &["--resume", "local-id"],
            &["-c"],
            &[
                "-r",
                "local-id",
                "--fork-session",
                "--session-id",
                DESTINATION,
            ],
        ];
        for args in cases {
            assert_eq!(validate_args(args), Ok(()), "{args:?}");
        }
        assert_eq!(
            validate_args(&["-c", "--session-id", DESTINATION]),
            Err(ValidationError::plain(
                "--session-id with --resume or --continue requires --fork-session"
            ))
        );
    }
}

/// A service command (`mcp`, `plugin`, `auth`, `agents`, `doctor`, `update`, …)
/// was parsed, so legacy dispatches that subcommand's action instead of the
/// default session action. Measured behaviour (legacy under bun, isolated HOME;
/// captures in `/e/tmp-a6/l6d-matrix{,2,3}.tsv`):
///
/// * `--plugin-dir . mcp list`, `--plugin-dir=. plugin list`, `--plugin-dir=…
///   --continue`, `--model`, `--permission-mode`, `--session-id`, `--resume=…`,
///   `--fork-session [--continue]`, `--output-format json`,
///   `--no-session-persistence`, `--system-prompt`, `--json-schema`,
///   `--input-format=stream-json`, `--include-partial-messages`,
///   `--replay-user-messages`, `--max-turns 0`, `--worktree=…`,
///   `--mcp-config={…}` and `--settings {}` all exit 0 with the subcommand's
///   own output: the subcommand action reads none of them. So none of those may
///   be refused here. (Space-form variadic flags such as `--tools Read mcp list`
///   never reach this function — they swallow `mcp list` as values, so no
///   command is parsed.)
/// * `-p mcp list` / `--print plugin list` exit 1: legacy skips
///   subcommand registration entirely in print mode (`src/main.tsx:3881-3896`),
///   so the tokens are prompt operands and commander refuses the second
///   (`error: too many arguments. Expected 1 argument but got 2.`). Print mode
///   therefore cannot dispatch a service command and this shape stays refused.
///   EXCEPT `open`: a `cc://` token makes legacy skip its print shortcut
///   (`isPrintMode && !isCcUrl`) and register subcommands, so `open` is parsed
///   and its handler decides; print+`open` is not refused here.
///   (`mcp list -p` is refused by legacy for the same argv-scan reason, but
///   Rust's subcommand grammar puts the trailing `-p` in `GenericArgs.args`,
///   so this layer cannot see it — a parser-shape gap in `cli_args.rs`.)
/// * `--settings ZZmissing.json mcp list` exits 1 with
///   `Error: Settings file not found: ZZmissing.json`: settings are read by
///   `init()` inside the `preAction` hook, which runs for subcommands. That
///   check must keep firing.
/// * Missing `--add-dir` directories, missing `--system-prompt-file` paths,
///   `--max-turns 0`, stream-json pairing and session-persistence rules are all
///   validated only inside the default action, so a subcommand never sees them
///   (measured: every one of those argv shapes exits 0).
///
/// `--provider`, `--api-format`, `--base-url`, `--max-tokens`, `--hooks-config`,
/// `--migrate-session` and `--rewind-to` are Rust extensions with no legacy
/// declaration; legacy answers `error: unknown option '<flag>'` for any argv.
/// They stay refused rather than being silently ignored.
fn validate_service_command(options: &Options) -> Result<(), ValidationError> {
    // `open` is the one subcommand print mode still parses: legacy's print
    // shortcut is `isPrintMode && !isCcUrl` (`src/main.tsx:3888-3896`), so a
    // `cc://` token keeps subcommand registration alive and the URL is rewritten
    // to `open <url> …` first (Rust: `direct_connect::rewrite_connect_argv`,
    // main.rs:1365). Validation must not preempt the open handler's own decision
    // (it decides whether its `-p` spelling is usable). Measured: the explicit
    // `-p open cc://host -p hi` shape is parsed by legacy and then refused for
    // arity, not by the print shortcut.
    let print_reaches_dispatch = matches!(
        options.command.as_ref(),
        Some(crate::cli_args::Command::Open(_))
    );
    if options.print && !print_reaches_dispatch {
        return Err(invalid("service commands cannot be combined with --print"));
    }
    for (used, name) in [
        (options.api_format.is_some(), "--api-format"),
        (options.provider.is_some(), "--provider"),
        (options.base_url.is_some(), "--base-url"),
        (options.max_tokens.is_some(), "--max-tokens"),
        (options.hooks_config.is_some(), "--hooks-config"),
        (options.migrate_session.is_some(), "--migrate-session"),
        (options.rewind_to.is_some(), "--rewind-to"),
    ] {
        if used {
            return Err(invalid(format!(
                "{name} cannot be combined with a service command"
            )));
        }
    }
    validate_settings_source(options.settings.as_deref())
}

/// Legacy's system-prompt file handling (`src/main.tsx:1348-1389`) resolves the
/// flag and reads it before the run starts; a missing file exits 1 with
/// `Error: <label> file not found: <resolved>` from the CLI's own exit path, not
/// the generic `codeness:` runtime prefix. The read itself stays in
/// `main::system_prompt` — this only reproduces the not-found arm at the same
/// pre-run point.
fn validate_system_prompt_files(options: &Options) -> Result<(), ValidationError> {
    for (path, label) in [
        (
            options.system_prompt_file.as_deref(),
            "System prompt file not found",
        ),
        (
            options.append_system_prompt_file.as_deref(),
            "Append system prompt file not found",
        ),
    ] {
        let Some(path) = path else { continue };
        let resolved = resolved_lexical_path(Path::new(path));
        // Only ENOENT takes this arm in legacy; an existing-but-unreadable
        // path reports its own read error later.
        if !resolved.exists() {
            return Err(ValidationError::red(format!(
                "{label}: {}",
                resolved.display()
            )));
        }
    }
    Ok(())
}

/// Node `path.resolve`'s lexical normalization for one path: make it absolute
/// against the cwd, drop `.` components and collapse `..` without touching the
/// filesystem (the file may not exist).
fn resolved_lexical_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Legacy's `isNonInteractive` (`src/main.tsx:806-809`): `--print`,
/// `--init-only`, `--sdk-url`, or a stdout that is not a TTY. Read from
/// **stdout**, not stdin. `--sdk-url` is a presence test here, matching
/// legacy's raw `startsWith('--sdk-url')` scan even for an empty value. The
/// caller-visible seam stays the `Options` struct plus the real stdout
/// tty-ness, matching `main.rs::session_is_non_interactive`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_non_interactive_session(options: &Options) -> bool {
    is_non_interactive_session_with_stdout(options, std::io::stdout().is_terminal())
}

/// [`is_non_interactive_session`] with the stdout tty-ness injected, so the
/// TTY half of legacy's four-term OR is assertable without a terminal.
fn is_non_interactive_session_with_stdout(options: &Options, stdout_is_terminal: bool) -> bool {
    options.print || options.init_only || options.sdk_url.is_some() || !stdout_is_terminal
}

/// The `--no-session-persistence` gate (`src/main.tsx:1861-1865`): the MESSAGE
/// is verbatim; the predicate is legacy's `isNonInteractiveSession`
/// (`src/main.tsx:806-809`), NOT `print && input == stream-json` as an
/// earlier version of this check claimed. Legacy rejects only when the run is
/// INTERACTIVE: a piped-stdout run (`!process.stdout.isTTY`) and an
/// `--init-only` run are both non-interactive there, so both are ACCEPTED
/// with `--no-session-persistence`, while the old predicate rejected both
/// unless `--input-format=stream-json` was also passed (which legacy never
/// gates on). The old comment calling this block "verbatim" was false on the
/// predicate even though the text matched.
fn no_session_persistence_error(
    options: &Options,
    stdout_is_terminal: bool,
) -> Result<(), ValidationError> {
    if options.no_session_persistence
        && !is_non_interactive_session_with_stdout(options, stdout_is_terminal)
    {
        return Err(invalid(
            "--no-session-persistence can only be used with --print mode.",
        ));
    }
    Ok(())
}

/// Legacy's `eagerParseCliFlag('--setting-sources')` runs during module
/// evaluation, before commander can answer `--version`. Return the exact
/// user-facing line when that early read rejects the value; `None` preserves
/// the ordinary version fast path for absent/valid sources.
///
/// This intentionally mirrors eager parsing rather than using `Options`: the
/// first space-separated or `=`-separated occurrence wins, and even an
/// option-shaped next token is its value. In particular,
/// `--setting-sources --version` is an invalid source, not a version request.
pub fn eager_setting_sources_error(argv: &[String]) -> Option<String> {
    let value = argv.iter().skip(1).enumerate().find_map(|(index, token)| {
        token
            .strip_prefix("--setting-sources=")
            .map(str::to_owned)
            .or_else(|| {
                (token == "--setting-sources")
                    .then(|| argv.get(index + 2).cloned())
                    .flatten()
            })
    })?;
    crate::config::parse_setting_sources_flag(&value)
        .err()
        .map(|message| format!("Error processing --setting-sources: {message}"))
}

#[cfg(test)]
mod eager_setting_sources_tests {
    use super::eager_setting_sources_error;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn first_setting_sources_occurrence_is_parsed_before_later_cli_flags() {
        let invalid_option_value = concat!(
            "Error processing --setting-sources: Invalid setting source: --version. ",
            "Valid options are: user, project, local",
        );
        assert_eq!(
            eager_setting_sources_error(&argv(&["codeness", "--setting-sources", "--version",])),
            Some(invalid_option_value.to_owned()),
        );
        assert_eq!(
            eager_setting_sources_error(&argv(&[
                "codeness",
                "--setting-sources=user",
                "--setting-sources=bogus",
            ])),
            None,
        );
        assert_eq!(
            eager_setting_sources_error(&argv(&["codeness", "--setting-sources=user,project",])),
            None,
        );
    }
}

fn validate_settings_source(value: Option<&str>) -> Result<(), ValidationError> {
    let Some(value) = value else { return Ok(()) };
    // Legacy `if (settingsFile)` (`src/main.tsx:505`) ignores an empty
    // `--settings` value rather than rejecting it.
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    // `looksLikeJson = trim().startsWith('{') && trim().endsWith('}')`
    // (`src/main.tsx:434-436`). A value that only starts with `{` is treated as
    // a FILE PATH, so its refusal is the missing-file sentence below rather
    // than a JSON parse error.
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        serde_json::from_str::<serde_json::Value>(trimmed)
            .map(|_| ())
            .map_err(|_| ValidationError::red("Invalid JSON provided to --settings"))
    } else {
        // A path: legacy resolves it and reads it immediately; ENOENT prints
        // `Error: Settings file not found: <resolved>` and exits 1
        // (`src/main.tsx:456-469`).
        let resolved = resolved_lexical_path(Path::new(trimmed));
        if !resolved.exists() {
            return Err(ValidationError::red(format!(
                "Settings file not found: {}",
                resolved.display()
            )));
        }
        Ok(())
    }
}
