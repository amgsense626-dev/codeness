use std::{path::PathBuf, str::FromStr};

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};

use crate::{config, mcp};

#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
    StreamJson,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum InputFormat {
    #[default]
    Text,
    StreamJson,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    BypassPermissions,
    DontAsk,
    Plan,
    Auto,
}

/// Accepted `--permission-mode` spellings.
///
/// Legacy declares the option with `.argParser(String).choices(PERMISSION_MODES)`
/// (`src/main.tsx:994`), and `PERMISSION_MODES` is `EXTERNAL_PERMISSION_MODES`
/// plus `auto` ONLY when the `TRANSCRIPT_CLASSIFIER` build feature is on
/// (`src/types/permissions.ts:16-38`). Measured in this restored tree — no
/// bundler pass, plain `bun run` — that feature is OFF, so the live legacy
/// domain is exactly
/// `acceptEdits | bypassPermissions | default | dontAsk | plan`
/// (`.loop/r51-lanes/r51-legacy-parser-oracle.txt`, and the same 5 names appear
/// in legacy's own rejection text).
///
/// The kebab-case aliases this function used to accept (`accept-edits`,
/// `bypass-permissions`, `dont-ask`) are NOT in that list: commander rejects
/// them with `error: option '--permission-mode <mode>' argument 'accept-edits'
/// is invalid. Allowed choices are …`. They were silently-accepted typos on the
/// Rust side, which is the looser-and-more-dangerous direction for a permission
/// control, so they are gone. Nothing else in the tree used them — the only
/// non-test hits for those spellings are `permissions::PermissionMode::parse`
/// (`rust/permissions.rs:366-370`, a DIFFERENT enum that reads settings and
/// session JSON, untouched here) and `scripts/round-runner.ps1:174`, which
/// passes the camelCase `--permission-mode bypassPermissions`.
///
/// KEPT DIVERGENCE — `auto`. It is legacy's internal classifier mode, unreachable
/// through this CLI's parser by the measurement above but load-bearing here:
/// `main.rs:253` gates it (`permission mode auto requires an approval engine`)
/// and `main.rs:5266 the_skip_flag_rescues_auto_from_the_approval_bail` parses
/// `--permission-mode auto` and `expect`s the parse to succeed, as does
/// `auto_permission_is_parseable_for_explicit_validation` below. Dropping it
/// would break two tests in files this lane does not own, so the divergence is
/// recorded instead: Rust accepts one spelling legacy rejects.
impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "default" => Ok(Self::Default),
            "acceptEdits" => Ok(Self::AcceptEdits),
            "bypassPermissions" => Ok(Self::BypassPermissions),
            "dontAsk" => Ok(Self::DontAsk),
            "plan" => Ok(Self::Plan),
            "auto" => Ok(Self::Auto),
            _ => Err(format!("unsupported permission mode {value}")),
        }
    }
}

/// The commander-layer version label, for `-v`/`--version` runs that carry any
/// other argv.
///
/// Legacy's `.version(\`${MACRO.VERSION} (Claude Code)\`, '-v, --version', ...)`
/// (`src/main.tsx:3814`) is the label commander prints; the separate zero-import
/// fast path (`src/entrypoints/cli.tsx:40`, mirrored by `bootstrap::classify`,
/// which only fires when `--version`/`-v`/`-V` is the WHOLE argv) prints
/// `(CodeNess Legacy)` instead — legacy's two paths disagree with each other, and
/// `bootstrap::version_line` already owns that one. This is the commander path,
/// so `-v -p hi` and `--version --model opus` print it.
///
/// It is a `LazyLock<String>` rather than a call inside the attribute because
/// clap's `Command::version` takes `IntoResettable<Str>` and `Str` has no
/// `From<String>` (`clap_builder-4.6.7/src/builder/command.rs:2119`), so the
/// value must be a `&'static str`.
///
/// RESIDUAL DIVERGENCE (deliberate, and outside this file's ownership): clap
/// renders `ArgAction::Version` as `"{display_name} {version}\n"`
/// (`clap_builder-4.6.7/src/builder/command.rs:4895-4910`) and `main.rs` prints
/// that error verbatim for `ErrorKind::DisplayVersion`, so the line here comes
/// out as `codeness 0.1.0-legacy (Claude Code)` where legacy's commander prints
/// `0.1.0-legacy (Claude Code)`. The label and the `(Claude Code)` suffix are now
/// legacy's; only clap's own `{name} ` prefix is not. Two candidate fixes were
/// tried and BOTH fail, so do not reach for them: `render_version()` is the same
/// format string (prefix included), and `display_name = ""` yields a LEADING
/// SPACE — `" 0.1.0-legacy (Claude Code)"` — while changing nothing else
/// (`-h` measured identical with and without it). What works is printing the
/// label directly from the `DisplayVersion` arm in `main.rs`, a file this lane
/// does not own; see `## Wiring requests for the orchestrator` in
/// `.loop/r51-lanes/LANE-13-flags.md`. Until then only the shape is exact
/// (`-v` yes, `-V` no, rc 0, stdout, one trailing newline) and the prefix is not.
static COMMANDER_VERSION_LINE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{} (Claude Code)", crate::bootstrap::legacy_version()));

/// The commander version label without clap's `{display_name} ` prefix — the
/// exact bytes legacy's commander prints for `-v`/`--version` alongside any
/// other argv. `main.rs`'s `DisplayVersion` arm prints this directly instead
/// of clap's rendered error (which is `"{display_name} {version}\n"`).
pub fn commander_version_line_text() -> &'static str {
    COMMANDER_VERSION_LINE.as_str()
}

/// What the token after an option is, when that option is spelled without `=`.
///
/// This mirrors commander's `option.required` vs `option.optional` split
/// (`commander@13.1.0/lib/command.js:1762-1772`): a required option consumes
/// the next token unconditionally (`--name --help` takes `--help` as the
/// VALUE), while an optional-value option only consumes a token that is not
/// option-shaped (`--debug --help` leaves `--help` alone and requests help).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ValueNext {
    Required,
    Optional,
}

/// A recognised option that has not yet taken its value. `variadic` keeps the
/// scan consuming later non-option tokens the way commander's
/// `activeVariadicOption` does, so `--tools Read mcp --help` never mistakes
/// the swallowed `mcp` for a subcommand.
#[derive(Clone, Copy)]
struct PendingValue {
    kind: ValueNext,
    variadic: bool,
}

/// What `arg` does to the following token, if anything. clap's `num_args` is
/// the metadata commander's `required`/`optional` distinction maps onto: an
/// optional value's range starts at zero, and a variadic one allows more than
/// one value.
fn value_next_for(arg: &clap::Arg) -> Option<PendingValue> {
    if !arg.get_action().takes_values() {
        return None;
    }
    let (required, variadic) = arg
        .get_num_args()
        .map(|range| (range.min_values() >= 1, range.max_values() > 1))
        .unwrap_or((true, false));
    Some(PendingValue {
        kind: if required {
            ValueNext::Required
        } else {
            ValueNext::Optional
        },
        variadic,
    })
}

/// Fold commander's separated required-value spelling into clap's attached
/// spelling so clap consumes exactly the tokens commander does.
///
/// Commander shifts the NEXT token unconditionally for a required option
/// (`commander@13.1.0/lib/command.js`, `parseOptions`: `const value =
/// args.shift()`), so `--agent --version` hands `"--version"` to the option and
/// never sees a version request. It consumes an option-shaped next token the
/// same way for a variadic option's FIRST value, but after that
/// `activeVariadicOption` stops at the next option-shaped token. clap instead
/// parses an option-shaped separated token as a new option unless the argument
/// carries `allow_hyphen_values`, and that flag on a variadic argument would
/// also swallow every later flag. Rewriting just the swallowed token to the
/// attached form (`--agent=--version`) reproduces commander's consumption while
/// every other token keeps clap's own option/subcommand logic.
///
/// Optional (`num_args = 0..=1`) values are deliberately untouched: commander
/// only takes a following token when it is not option-shaped, which is already
/// clap's behaviour. A `--` in value position is a value (`--agent --`); a
/// standalone `--` ends the rewrite and is passed through.
fn rewrite_required_option_values(command: &clap::Command, argv: &[String]) -> Vec<String> {
    let Some(argv0) = argv.first() else {
        return Vec::new();
    };
    let option_shaped = |token: &str| token.len() > 1 && token.starts_with('-');
    let mut out: Vec<String> = Vec::with_capacity(argv.len());
    out.push(argv0.clone());
    let mut current = command.clone();
    let mut index = 1;
    let mut operand_seen = false;
    let mut variadic_active = false;

    while index < argv.len() {
        let token = &argv[index];
        if token == "--" {
            out.extend_from_slice(&argv[index..]);
            break;
        }
        if variadic_active {
            if !option_shaped(token) {
                out.push(token.clone());
                index += 1;
                continue;
            }
            variadic_active = false;
        }
        if let Some(body) = token.strip_prefix("--") {
            let (name, inline) = match body.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (body, None),
            };
            let Some(arg) = current
                .get_arguments()
                .find(|arg| arg.get_long() == Some(name))
            else {
                // Commander stops dispatching subcommands once a token lands in
                // its unknown bucket; clap refuses that token first anyway, so
                // the unchanged tail only has to keep its own spelling.
                out.extend_from_slice(&argv[index..]);
                break;
            };
            out.push(token.clone());
            index += 1;
            // `--long=value` already carries its value; commander's attached
            // branch does not arm `activeVariadicOption`, so neither does this.
            if inline.is_none()
                && let Some(pending) = value_next_for(arg)
                && pending.kind == ValueNext::Required
                && index < argv.len()
            {
                variadic_active = pending.variadic;
                let value = argv[index].clone();
                if option_shaped(&value) {
                    let last = out.last_mut().expect("the option was just pushed");
                    last.push('=');
                    last.push_str(&value);
                } else {
                    out.push(value);
                }
                index += 1;
            }
            continue;
        }
        if option_shaped(token) {
            let mut chars = token.chars();
            chars.next();
            let short = chars.next().unwrap_or(' ');
            let attached = token.get(2..).unwrap_or("");
            let Some(arg) = current
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short))
            else {
                out.extend_from_slice(&argv[index..]);
                break;
            };
            out.push(token.clone());
            index += 1;
            // A non-empty remainder is already the attached value (`-nfoo`).
            if attached.is_empty()
                && let Some(pending) = value_next_for(arg)
                && pending.kind == ValueNext::Required
                && index < argv.len()
            {
                variadic_active = pending.variadic;
                let value = argv[index].clone();
                if option_shaped(&value) {
                    // clap reads everything after the short as its value.
                    let last = out.last_mut().expect("the option was just pushed");
                    last.push_str(&value);
                } else {
                    out.push(value);
                }
                index += 1;
            }
            continue;
        }
        if !operand_seen {
            let sub = current
                .get_subcommands()
                .find(|sub| {
                    sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token)
                })
                .cloned();
            if let Some(sub) = sub {
                current = sub;
                out.push(token.clone());
                index += 1;
                continue;
            }
        }
        operand_seen = true;
        out.push(token.clone());
        index += 1;
    }
    out
}

/// Which argv token, if any, is a help or version request that commander would
/// honour even though an earlier token fails clap's whole-argv validation.
///
/// Commander parses in two passes (`commander@13.1.0/lib/command.js:1532-1617`):
/// `parseOptions` sorts tokens into operands and an `unknown` bucket, and only
/// afterwards does `_outputHelpIfRequested` scan that bucket for a help flag.
/// Two consequences the port must reproduce:
///
/// * A help token not in a value position wins over an unknown option, a bad
///   short flag, or a surplus positional — `--bogus --help`, `-V --help`,
///   `hello there --help`, and `mcp --bogus --help` all print help at rc 0
///   (measured against the legacy CLI).
/// * `--version`/`-v` is a REGISTERED option, so parseOptions exits on it
///   during that scan, before the deferred help check: `--help --version`
///   prints the version in legacy even though `--help` comes first. After a
///   literal `--` it is an operand and no longer counts.
///
/// The `--` rule is the subtle half, measured rather than inferred (legacy rc
/// and stream):
///
/// ```text
/// --bogus --help                  0   help     (`--help` lands in `unknown`)
/// --bogus -- --help               0   help     (`--` is kept in `unknown`)
/// -- --help                       1   operand; help is not scanned
/// -- -h                           1   operand; help is not scanned
/// -- --bogus --help               1   operand tail; help is not scanned
/// -- foo --help                   1   too many arguments (operand ends scan)
/// --no-chrome -- --help           1   session  (recognised flag, then operand)
/// -p -- --help                    0   print    (print mode, empty stdin)
/// hello there -- --help           1   too many arguments
/// --name -- --help                0   help     (`--` is consumed as the VALUE)
/// -V -- --help                    0   help     (unknown bucket keeps scanning)
/// --help --version                0   version  (version wins in any order)
/// ```
///
/// So a separator with no earlier unknown token ends the help scan: everything
/// after it is an operand, including `--help` and `--version`. Once an
/// unrecognised token has switched commander to its `unknown` bucket, `--` and
/// everything after it stay in that bucket and are still scanned for a help
/// flag — but not for a version flag, because parseOptions has already stopped
/// tokenising options there.
///
/// Value positions are respected through clap's own metadata, so the rule
/// cannot drift from the parser: `--name --help` does not request help,
/// `--debug --help` does. Subcommand descent happens only while no operand and
/// no unknown token has been seen (commander's `enablePositionalOptions`
/// gate), which keeps `hello mcp --help` on the top-level page while letting
/// `mcp --bogus --help` render mcp's.
///
/// The returned path is the command whose page legacy would print; `main.rs`
/// renders it with [`render_help_for_path`] so the bytes are clap's own.
pub fn help_request_prefix(argv: &[String]) -> Option<EarlyExit> {
    use clap::CommandFactory;

    let command = Options::command();
    // A declared value that commander rejects while scanning throws BEFORE its
    // deferred help check. `--help --input-format bogus` therefore exits 1 in
    // legacy; answering the help request first (as clap would) is wrong. The
    // caller reaches the parser, which re-validates and returns the same error.
    if let Some(LegacyScan::Invalid(_)) = commander_scan(&command, argv) {
        return None;
    }
    let mut current = command.clone();
    let mut path: Vec<String> = Vec::new();
    let mut after_separator = false;
    let mut queue: std::collections::VecDeque<String> = argv.iter().skip(1).cloned().collect();
    let mut value_next: Option<PendingValue> = None;
    let mut variadic_active = false;
    let mut unknown = false;
    let mut scanning_unknown_tail = false;
    let mut operand_seen = false;
    let mut help: Option<(Vec<String>, bool)> = None;

    while let Some(token) = queue.pop_front() {
        let option_shaped = token.len() > 1 && token.starts_with('-');
        if let Some(pending) = value_next.take() {
            variadic_active = pending.variadic;
            if pending.kind == ValueNext::Required || !option_shaped {
                continue;
            }
            // An optional value leaves an option-shaped token in the stream;
            // fall through and read it as the option it is.
        }
        if variadic_active {
            if !option_shaped {
                continue;
            }
            variadic_active = false;
        }
        if token == "--" {
            if unknown {
                // parseOptions keeps the separator in the unknown bucket and
                // stops option processing; the help scan still runs over it.
                scanning_unknown_tail = true;
            } else {
                // A delimiter is consumed for option parsing, but everything
                // that follows is an operand and cannot request help.
                after_separator = true;
            }
            continue;
        }
        if (token == "--help" || token == "-h") && !after_separator {
            // After a separator with no earlier unknown token the flag is an
            // operand, not a request. Otherwise it is not a REGISTERED
            // commander option, so it lands in the same `unknown` bucket an
            // unrecognised option does; that also blocks any later subcommand
            // dispatch (`--help mcp` stays on the top-level page). Keep
            // scanning: `--version` still wins if it appears later. The FIRST
            // help spelling decides the page.
            unknown = true;
            if help.is_none() {
                help = Some((path.clone(), token == "--help"));
            }
            continue;
        }
        if (token == "--version" || token == "-v") && !scanning_unknown_tail && !after_separator {
            return Some(EarlyExit::Version);
        }
        if after_separator || scanning_unknown_tail {
            // parseOptions stops interpreting the operand tail as options.
            // Commander's deferred help pass only considers unknown tokens, not
            // ordinary operands after `--`.
            continue;
        }
        if let Some(name) = token.strip_prefix("--") {
            let name = name.split('=').next().unwrap_or(name);
            if let Some(arg) = current
                .get_arguments()
                .find(|arg| arg.get_long() == Some(name))
            {
                if !token.contains('=') {
                    value_next = value_next_for(arg);
                }
            } else {
                unknown = true;
            }
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            let mut chars = token.chars();
            chars.next();
            let short = chars.next().unwrap_or(' ');
            let attached = token.get(2..).unwrap_or("");
            if let Some(arg) = current
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short))
            {
                if arg.get_action().takes_values() {
                    // `-suser` binds `user`; bare `-s` takes the next token.
                    if attached.is_empty() {
                        value_next = value_next_for(arg);
                    }
                } else if !attached.is_empty() {
                    // A boolean inside a cluster pushes the remainder back
                    // (`-ph` → `-p`, then `-h`), commander's combo arm.
                    queue.push_front(format!("-{attached}"));
                }
            } else {
                unknown = true;
            }
            continue;
        }
        // A bare word. Only the FIRST operand may select a subcommand:
        // commander's positional-options gate requires an empty operand and
        // unknown list before it dispatches.
        if !operand_seen
            && !unknown
            && matches!(token.as_str(), "rc" | "sync" | "bridge" | "assistant")
        {
            // Bridge fast-path aliases have no clap subcommand variant; keeping
            // them in the path makes `rc --help` a subcommand-first request, so
            // the bridge host prints its own help instead of the top-level page.
            path.push(token);
            continue;
        }
        if !operand_seen && !unknown {
            let sub = current
                .get_subcommands()
                .find(|sub| sub.get_name() == token || sub.get_all_aliases().any(|a| a == token))
                .cloned();
            if let Some(sub) = sub {
                path.push(token);
                current = sub;
                continue;
            }
        }
        operand_seen = true;
    }

    help.map(|(path, long)| EarlyExit::Help { path, long })
}

/// Resolve a command path (`["mcp"]`) against the top-level command.
fn command_for_path(root: &clap::Command, path: &[String]) -> Option<clap::Command> {
    let mut current = root.clone();
    for name in path {
        let next = current
            .get_subcommands()
            .find(|sub| sub.get_name() == name)
            .cloned()?;
        current = next;
    }
    Some(current)
}

/// Render the page clap prints when a help flag is requested at `path`.
///
/// `long` selects the spelling legacy's commander-equivalent invocation used:
/// `--help` reaches clap's LONG page, `-h` its short page. The empty path
/// re-enters clap with the REAL `argv[0]` and that spelling, so the bytes are
/// exactly those of a plain invocation (measured: the short page is 6,430 B,
/// the long page 24,857 B). A non-empty path renders that subcommand with the
/// same short/long distinction (`mcp -h` vs `mcp --help`).
pub fn render_help_for_path(argv0: &str, path: &[String], long: bool) -> String {
    use clap::CommandFactory;

    let flag = if long { "--help" } else { "-h" };
    let mut argv = vec![argv0.to_owned()];
    argv.extend(path.iter().cloned());
    argv.push(flag.to_owned());
    if let Err(error) = Options::try_parse_from(argv) {
        return error.to_string();
    }
    let root = Options::command();
    let mut command = command_for_path(&root, path).unwrap_or(root);
    if long {
        command.render_long_help().to_string()
    } else {
        command.render_help().to_string()
    }
}

/// What commander would do before clap validates the whole argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyExit {
    /// Print the help page of this subcommand path (empty = top level).
    /// `long` is the spelling that triggered the scan: `--help` → true,
    /// `-h` → false; clap renders different pages for the two.
    Help { path: Vec<String>, long: bool },
    /// Print the commander version label.
    Version,
}

/// Which compatibility flags appeared on the command line, as opposed to
/// taking their clap default.
///
/// Legacy's `--sdk-url` promotion (`src/main.tsx:1242-1257`) is phrased with
/// JavaScript's "undefined" tests (`if (!inputFormat)`, `if (!outputFormat)`),
/// which is what distinguishes `<absent>` from an explicit `text`. A parsed
/// [`Options`] cannot express that distinction because the formats carry clap
/// defaults, so [`parse_with_explicit`] reports it from clap's own
/// [`clap::parser::ValueSource`] — not from a second, independent argv scan
/// that could drift from the parser's value-position rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExplicitFlags {
    pub input_format: bool,
    pub output_format: bool,
}

/// Does commander's one-pass scan reach `--version` / `-v`?
///
/// Legacy calls `program.version()` and exits the moment the scan reaches the
/// flag, before any relation-level validation, so `--tmux --version` prints the
/// version while `--model --version` does not (the token is that option's
/// value). [`commander_scan`] already encodes those rules; this exposing
/// wrapper lets `bootstrap::classify` take the version fast path for shapes
/// where `--version` is not the only argument.
pub fn version_requested(argv: &[String]) -> bool {
    use clap::CommandFactory;
    matches!(
        commander_scan(&Options::command(), argv),
        Some(LegacyScan::Version)
    )
}

/// Parse argv exactly like [`Options::try_parse_from`], plus the flag-presence
/// facts [`ExplicitFlags`] carries.
///
/// `DisplayHelp` / `DisplayVersion` and every ordinary parse error come back
/// unchanged, so `main.rs`'s early-exit arms keep working; the one exception is
/// the diagnostic for a valued `--tmux` (see
/// [`legacy_unknown_option_for_a_valued_tmux`]).
pub fn parse_with_explicit(argv: &[String]) -> Result<(Options, ExplicitFlags), clap::Error> {
    use clap::parser::ValueSource;
    use clap::{CommandFactory, FromArgMatches};

    let command = Options::command();
    // Commander throws on a bad declared value while it scans, before either
    // its deferred help check or any whole-argv validation. Running the same
    // one-pass scan first reproduces that order for `--help --input-format
    // bogus` and `--bogus --input-format bogus` (both rc 1 with the choice
    // error in legacy), and keeps `--version --input-format bogus` at rc 0.
    if let Some(LegacyScan::Invalid(error)) = commander_scan(&command, argv) {
        return Err(error);
    }
    // Commander and clap disagree about an option-shaped token that follows a
    // required-value option: commander takes it as the value, clap starts a new
    // option. Fold those values into the attached spelling before clap sees
    // them; `commander_scan` above still reads the ORIGINAL argv, so the
    // pre-scan diagnostics keep legacy's bytes.
    let rewritten = rewrite_required_option_values(&command, argv);
    let matches = command
        .clone()
        .try_get_matches_from(&rewritten)
        .map_err(|error| {
            commander_diagnostic(
                &command,
                argv,
                legacy_unknown_option_for_a_valued_tmux(error),
            )
        })?;
    let options = Options::from_arg_matches(&matches)
        .map_err(|error| commander_diagnostic(&command, argv, error))?;
    if let Some(error) = commander_verb_unknown_option(&command, &options) {
        return Err(error);
    }
    let explicit = ExplicitFlags {
        input_format: matches.value_source("input_format") == Some(ValueSource::CommandLine),
        output_format: matches.value_source("output_format") == Some(ValueSource::CommandLine),
    };
    Ok((options, explicit))
}

/// Reshape clap's refusal of `--tmux=<value>` into commander's.
///
/// Commander only honours `--name=value` for options that TAKE a value: its
/// scanner accepts the `=` form when `option.required || option.optional`
/// (`commander/lib/command.js:1802-1808`), and otherwise the whole token lands
/// in the unknown bucket, which is reported verbatim
/// (`:1812`, `:2095` -> `error: unknown option '--tmux=classic'`). `--tmux` is
/// boolean (`src/main.tsx:3818`) even though its help text advertises the
/// `--tmux=classic` spelling, so legacy refuses that spelling as a FLAG.
///
/// clap agrees on the accept/reject decision but splits the token: it reports
/// `TooManyValues` naming the VALUE ("unexpected value 'classic' for '--tmux'
/// found"). Only the diagnostic is reshaped here — the error is returned
/// untouched for every other argument, so no argv changes its accept/reject
/// outcome, and the value-position rules stay clap's own.
///
/// The whole token is what gets named because that is what the user typed and
/// what legacy's own help recommends; "unexpected value 'classic'" reads as
/// "wrong value" for a flag that takes none.
///
/// Diagnostics: `main.rs` prints a clap error bare, with no program prefix —
/// commander's parser refusals start at `error:` itself
/// (`commander/lib/command.js:2095`) — so the refusal line is
/// `error: unknown option '--tmux=classic'`, legacy's own sentence (any
/// tip/usage trailer aside). Runtime errors still carry `codeness:`. Same rc (1)
/// and same stream (stderr).
fn legacy_unknown_option_for_a_valued_tmux(error: clap::Error) -> clap::Error {
    use clap::error::{ContextKind, ContextValue, ErrorKind};

    let attached = match (
        error.get(ContextKind::InvalidArg),
        error.get(ContextKind::InvalidValue),
    ) {
        (Some(ContextValue::String(argument)), Some(ContextValue::String(value)))
            if argument == "--tmux" =>
        {
            Some(format!("{argument}={value}"))
        }
        _ => None,
    };
    match attached {
        Some(token) => {
            // commander appends `(Did you mean --tmux?)` when the typed token
            // is within Damerau-Levenshtein distance 3 of `--tmux`
            // (`suggestSimilar.ts`: strip `--`, then require score > 0.4), which
            // for `--tmux=<v>` means `1 + len(v) <= 3`, i.e. at most two
            // characters of value (`--tmux=`, `--tmux=x`, `--tmux=cl`).
            let suggestion = token
                .strip_prefix("--tmux=")
                .is_some_and(|value| value.chars().count() <= 2);
            let trailer = if suggestion {
                "(Did you mean --tmux?)\n"
            } else {
                ""
            };
            clap::Error::raw(
                ErrorKind::UnknownArgument,
                format!("unknown option '{token}'\n{trailer}"),
            )
        }
        None => error,
    }
}

// ---------------------------------------------------------------------------
// Commander-shaped parse diagnostics (cli-GEN-1..4, cli-048/034/089/087/117/118/120/121,
// cli-GEN-5, cli-042b)
// ---------------------------------------------------------------------------
//
// clap and commander disagree on the *wording* of every parse refusal even when
// they agree on the accept/reject decision: clap adds a `tip:`/`Usage:` trailer,
// upper-cases metavariables, and uses its own sentences. Legacy's commander
// emits one bare line starting at `error:` (`commander@13.1.0/lib/command.js:2095`).
// The measurement table is `.loop/parity-loop/findings-cli.tsv`; every string
// below was reproduced against the real legacy binary under bun.
//
// The mapping lives at this one entry point so `main.rs`'s error arm keeps
// printing clap's Display verbatim (`eprint!("{clap_error}")`) and gets legacy's
// bytes for free. A raw clap error renders as `error: {message}` with no usage
// or tip trailer; `message` therefore carries the trailing newline itself.

/// Legacy's declared value placeholder for options whose commander `.option(…)`
/// string is not just the lowercase long name (`src/main.tsx:974-1012`, `:3817-3874`).
const LEGACY_VALUE_NAMES: &[(&str, &str)] = &[
    ("add-dir", "directories..."),
    ("advisor", "model"),
    ("agent", "agent"),
    ("agent-color", "color"),
    ("agent-id", "id"),
    ("agent-name", "name"),
    ("agent-type", "type"),
    ("agents", "json"),
    ("append-system-prompt", "prompt"),
    ("append-system-prompt-file", "file"),
    ("betas", "betas..."),
    ("channels", "servers..."),
    ("dangerously-load-development-channels", "servers..."),
    ("debug-file", "path"),
    ("deep-link-last-fetch", "ms"),
    ("deep-link-repo", "slug"),
    ("effort", "level"),
    ("fallback-model", "model"),
    ("file", "specs..."),
    ("from-pr", "value"),
    ("input-format", "format"),
    ("json-schema", "schema"),
    ("max-budget-usd", "amount"),
    ("max-thinking-tokens", "tokens"),
    ("max-turns", "turns"),
    ("mcp-config", "configs..."),
    ("messaging-socket-path", "path"),
    ("model", "model"),
    ("name", "name"),
    ("output-format", "format"),
    ("parent-session-id", "id"),
    ("permission-mode", "mode"),
    ("permission-prompt-tool", "tool"),
    ("plugin-dir", "path"),
    ("prefill", "text"),
    ("remote", "description"),
    ("remote-control", "name"),
    ("resume", "value"),
    ("resume-session-at", "message id"),
    ("rewind-files", "user-message-id"),
    ("sdk-url", "url"),
    ("session-id", "uuid"),
    ("setting-sources", "sources"),
    ("settings", "file-or-json"),
    ("system-prompt", "prompt"),
    ("system-prompt-file", "file"),
    ("task-budget", "tokens"),
    ("tasks", "id"),
    ("team-name", "name"),
    ("teammate-mode", "mode"),
    ("teleport", "session"),
    ("thinking", "mode"),
    ("tools", "tools..."),
    ("allowed-tools", "tools..."),
    ("disallowed-tools", "tools..."),
    ("workload", "tag"),
    ("worktree", "name"),
];

// Keep the legacy four-value prefix in diagnostics; the remaining levels are Rust extensions.
const EFFORT_CHOICES: &str = "low, medium, high, max, xhigh, none, auto";

pub(crate) fn cli_effort_level(value: &str) -> Option<&'static str> {
    EFFORT_CHOICES
        .split(", ")
        .find(|level| level.eq_ignore_ascii_case(value))
}

/// Options whose value commander validates at parse time, with the exact
/// sentence it throws. `true` is commander's custom-argParser wording
/// ("It must be one of: …", no trailing period); `false` is `.choices(…)`'s
/// "Allowed choices are ….` with a period. Measured byte-for-byte per flag.
const LEGACY_CHOICES: &[(&str, bool, &str)] = &[
    ("input-format", false, "text, stream-json"),
    ("output-format", false, "text, json, stream-json"),
    (
        "permission-mode",
        false,
        "acceptEdits, bypassPermissions, default, dontAsk, plan",
    ),
    ("thinking", false, "enabled, adaptive, disabled"),
    ("teammate-mode", false, "auto, tmux, in-process"),
    ("effort", true, EFFORT_CHOICES),
];

fn find_long<'a>(command: &'a clap::Command, long: &str) -> Option<&'a clap::Arg> {
    command
        .get_arguments()
        .find(|arg| arg.get_long() == Some(long))
}

/// The `<placeholder>` legacy prints for `--{long}`.
fn legacy_value_name(command: &clap::Command, long: &str) -> String {
    if let Some((_, name)) = LEGACY_VALUE_NAMES.iter().find(|(flag, _)| *flag == long) {
        return (*name).to_owned();
    }
    find_long(command, long)
        .and_then(|arg| arg.get_value_names())
        .and_then(|names| names.first())
        .map(|name| name.to_string().to_ascii_lowercase())
        .unwrap_or_else(|| long.to_owned())
}

fn commander_missing_value(command: &clap::Command, long: &str) -> clap::Error {
    let name = legacy_value_name(command, long);
    // Commander prints the option's whole FLAGS string, so a declared short or
    // long alias leads: `-n, --name <name>`, `--allowedTools, --allowed-tools
    // <tools...>` (measured in probes/verify/cli/cli-058 and cli-012).
    let mut flags = String::new();
    if let Some(arg) = find_long(command, long) {
        if let Some(short) = arg.get_short() {
            flags.push_str(&format!("-{short}, "));
        }
        if let Some(aliases) = arg.get_visible_aliases() {
            for alias in aliases {
                flags.push_str(&format!("--{alias}, "));
            }
        }
    }
    clap::Error::raw(
        clap::error::ErrorKind::InvalidValue,
        format!("option '{flags}--{long} <{name}>' argument missing\n"),
    )
}

fn legacy_choice_accepts(long: &str, value: &str) -> bool {
    let Some((_, _, choices)) = LEGACY_CHOICES.iter().find(|(flag, _, _)| *flag == long) else {
        return true;
    };
    if long == "effort" {
        cli_effort_level(value).is_some()
    } else {
        choices.split(", ").any(|choice| choice == value)
    }
}

fn commander_choice_error(command: &clap::Command, long: &str, value: &str) -> Option<clap::Error> {
    let (_, must_be_one_of, choices) = LEGACY_CHOICES.iter().find(|(flag, _, _)| *flag == long)?;
    if legacy_choice_accepts(long, value) {
        return None;
    }
    let name = legacy_value_name(command, long);
    let sentence = if *must_be_one_of {
        format!("It must be one of: {choices}")
    } else {
        format!("Allowed choices are {choices}.")
    };
    Some(clap::Error::raw(
        clap::error::ErrorKind::InvalidValue,
        format!("option '--{long} <{name}>' argument '{value}' is invalid. {sentence}\n"),
    ))
}

fn commander_unknown_option(command: &clap::Command, token: &str) -> clap::Error {
    let mut message = format!("unknown option '{token}'");
    if let Some(suggestion) = legacy_suggestion(command, token) {
        message.push_str(&format!("\n(Did you mean {suggestion}?)"));
    }
    message.push('\n');
    clap::Error::raw(clap::error::ErrorKind::UnknownArgument, message)
}

/// Commander's `suggestSimilar` (`suggestSimilar.ts`): strip `--`, compare with
/// every long flag using edit distance, and suggest the best candidate scoring
/// above 0.4. Tokens carrying `=value` are never suggested (measured:
/// `--verbose=bogus` prints the bare line), matching commander's refusal to
/// score the attached form.
fn legacy_suggestion(command: &clap::Command, token: &str) -> Option<String> {
    let typed = token.strip_prefix("--")?;
    if typed.is_empty() || typed.contains('=') {
        return None;
    }
    let mut best: Option<(f64, String)> = None;
    // `--help` is commander's auto option; this clap grammar answers help from
    // `help_request_prefix`, so it may not be a declared clap arg. It is still
    // a suggestion candidate (`--hello` -> `(Did you mean --help?)`).
    let extra = ["help"];
    let candidates = command
        .get_arguments()
        .filter_map(|arg| arg.get_long())
        .chain(extra);
    for long in candidates {
        let longest = typed.chars().count().max(long.chars().count());
        if longest == 0 {
            continue;
        }
        let score = 1.0 - edit_distance(typed, long) as f64 / longest as f64;
        if score > 0.4 && best.as_ref().is_none_or(|(best, _)| score > *best) {
            best = Some((score, format!("--{long}")));
        }
    }
    best.map(|(_, flag)| flag)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != cb);
            current[j + 1] = substitution.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

/// The pre-scan's choice check. `--permission-mode` carries one port-only
/// accepted spelling (`auto`; this port's `PermissionMode::from_str` admits it
/// and two tests outside this lane depend on that), so that value is left
/// alone while every other one is validated with legacy's sentence.
fn scanned_choice_error(command: &clap::Command, long: &str, value: &str) -> Option<clap::Error> {
    // `auto` is the one spelling this port's `PermissionMode` accepts beyond
    // legacy's `.choices(...)`; keep that divergence rather than rejecting it
    // here. Every other value gets legacy's sentence, so `--permission-mode
    // bogus` is reported during the scan exactly like the other choice flags.
    if long == "permission-mode" && value == "auto" {
        return None;
    }
    commander_choice_error(command, long, value)
}

/// An immediate commander throw while it scans options. Commander validates a
/// declared value as it encounters it and exits on `--version` during the same
/// scan, while `--help` is deferred to a post-scan pass; clap instead validates
/// the whole argv up front (or returns `DisplayHelp` at the first help token).
/// Reproducing the order therefore needs its own one-pass scan.
enum LegacyScan {
    Invalid(clap::Error),
    Version,
}

fn commander_scan(command: &clap::Command, argv: &[String]) -> Option<LegacyScan> {
    let subcommands: Vec<String> = command
        .get_subcommands()
        .flat_map(|sub| {
            std::iter::once(sub.get_name().to_owned())
                .chain(sub.get_all_aliases().map(str::to_owned))
        })
        .collect();
    let mut pending: Option<(PendingValue, Option<String>)> = None;
    let mut variadic = false;
    let mut after_separator = false;
    let mut index = 1;
    while index < argv.len() {
        let token = &argv[index];
        if after_separator {
            index += 1;
            continue;
        }
        let option_shaped = token.len() > 1 && token.starts_with('-');
        if let Some((value_next, flag)) = pending.take() {
            if value_next.kind == ValueNext::Required || !option_shaped {
                if let Some(flag) = flag.as_deref()
                    && let Some(error) = scanned_choice_error(command, flag, token)
                {
                    return Some(LegacyScan::Invalid(error));
                }
                variadic = value_next.variadic;
                index += 1;
                continue;
            }
        }
        if variadic {
            if !option_shaped {
                index += 1;
                continue;
            }
            variadic = false;
        }
        if token == "--" {
            after_separator = true;
            index += 1;
            continue;
        }
        if token == "--help" || token == "-h" {
            index += 1;
            continue;
        }
        if token == "--version" || token == "-v" {
            return Some(LegacyScan::Version);
        }
        if let Some(body) = token.strip_prefix("--") {
            let (long, inline) = match body.split_once('=') {
                Some((long, value)) => (long, Some(value)),
                None => (body, None),
            };
            if let Some(arg) = find_long(command, long) {
                if let Some(value) = inline {
                    if let Some(error) = scanned_choice_error(command, long, value) {
                        return Some(LegacyScan::Invalid(error));
                    }
                } else if let Some(value_next) = value_next_for(arg) {
                    if value_next.kind == ValueNext::Required && index + 1 >= argv.len() {
                        return Some(LegacyScan::Invalid(commander_missing_value(command, long)));
                    }
                    pending = Some((value_next, Some(long.to_owned())));
                }
            }
            index += 1;
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            let mut chars = token.chars();
            chars.next();
            let short = chars.next().unwrap_or(' ');
            let attached = token.get(2..).unwrap_or("");
            if let Some(arg) = command
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short))
                && arg.get_action().takes_values()
                && attached.is_empty()
                && let Some(value_next) = value_next_for(arg)
            {
                if value_next.kind == ValueNext::Required && index + 1 >= argv.len() {
                    if let Some(long) = arg.get_long() {
                        return Some(LegacyScan::Invalid(commander_missing_value(command, long)));
                    }
                }
                pending = Some((value_next, arg.get_long().map(str::to_owned)));
            }
            index += 1;
            continue;
        }
        if subcommands.iter().any(|sub| sub == token) {
            break;
        }
        index += 1;
    }
    None
}

/// Count the operands clap would see, so a positional overflow can report
/// legacy's identical "got N" figure. Option values are skipped through clap's
/// own metadata, and everything after `--` is an operand.
fn operand_count(command: &clap::Command, argv: &[String]) -> usize {
    let mut count = 0;
    let mut pending: Option<PendingValue> = None;
    let mut variadic = false;
    let mut after_separator = false;
    let mut index = 1;
    while index < argv.len() {
        let token = &argv[index];
        if after_separator {
            count += 1;
            index += 1;
            continue;
        }
        let option_shaped = token.len() > 1 && token.starts_with('-');
        if let Some(value_next) = pending.take() {
            if value_next.kind == ValueNext::Required || !option_shaped {
                variadic = value_next.variadic;
                index += 1;
                continue;
            }
        }
        if variadic {
            if !option_shaped {
                index += 1;
                continue;
            }
            variadic = false;
        }
        if token == "--" {
            after_separator = true;
            index += 1;
            continue;
        }
        if let Some(body) = token.strip_prefix("--") {
            if let Some(arg) = find_long(command, body.split('=').next().unwrap_or(body))
                && !body.contains('=')
            {
                pending = value_next_for(arg);
            }
            index += 1;
            continue;
        }
        if token.starts_with('-') && token.len() > 1 {
            let short = token.chars().nth(1).unwrap_or(' ');
            if let Some(arg) = command
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short))
                && arg.get_action().takes_values()
                && token.len() == 2
            {
                pending = value_next_for(arg);
            }
            index += 1;
            continue;
        }
        count += 1;
        index += 1;
    }
    count
}

/// Rewrite a clap parse error into commander's diagnostic. Every arm was
/// measured against the legacy binary; see the module comment above.
fn commander_diagnostic(
    command: &clap::Command,
    argv: &[String],
    error: clap::Error,
) -> clap::Error {
    use clap::error::{ContextKind, ContextValue, ErrorKind};

    let invalid_arg = match error.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(value)) => Some(value.clone()),
        _ => None,
    };
    let invalid_value = match error.get(ContextKind::InvalidValue) {
        Some(ContextValue::String(value)) => Some(value.clone()),
        _ => None,
    };
    match error.kind() {
        ErrorKind::UnknownArgument => {
            if let Some(token) = invalid_arg {
                return commander_unknown_option(command, &token);
            }
        }
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => {
            if let Some(argument) = invalid_arg.as_deref() {
                // Value-validation errors name the arg with its placeholder
                // (`"--permission-mode <mode>"`), while unknown-argument errors
                // name the bare token. Take the flag token either way.
                let argument = argument.split_whitespace().next().unwrap_or(argument);
                let long = argument.strip_prefix("--").unwrap_or(argument);
                if let Some(value) = invalid_value.as_deref() {
                    if value.is_empty() && error.kind() == ErrorKind::InvalidValue {
                        return commander_missing_value(command, long);
                    }
                    if let Some(error) = commander_choice_error(command, long, value) {
                        return error;
                    }
                }
            }
        }
        ErrorKind::TooManyValues => {
            if let (Some(argument), Some(value)) =
                (invalid_arg.as_deref(), invalid_value.as_deref())
            {
                if let Some(long) = argument.strip_prefix("--") {
                    // A boolean given `=value`: commander keeps the whole token
                    // in its unknown bucket (`error: unknown option '--verbose=bogus'`).
                    return commander_unknown_option(command, &format!("--{long}={value}"));
                }
                let got = operand_count(command, argv);
                return clap::Error::raw(
                    ErrorKind::TooManyValues,
                    format!("too many arguments. Expected 1 argument but got {got}.\n"),
                );
            }
        }
        _ => {}
    }
    error
}

/// The four verbs still routed as `GenericArgs` (`setup-token`, `agents`,
/// `update`, `install`) scan their own tail and bail with a Rust-shaped usage
/// string (`<file>:line`), which `main.rs` prefixes with `codeness:`. Legacy's
/// commander refuses the same tokens with one bare line, so the unknown option
/// is caught here before dispatch. `--help`/`-h` is left alone: the ported help
/// text is printed by `commands::subcommand_help_text`.
fn commander_verb_unknown_option(
    command: &clap::Command,
    options: &Options,
) -> Option<clap::Error> {
    let (verb, args) = match options.command.as_ref()? {
        Command::SetupToken(args) => ("setup-token", args),
        Command::Agents(args) => ("agents", args),
        Command::Update(args) => ("update", args),
        Command::Install(args) => ("install", args),
        _ => return None,
    };
    if args
        .args
        .iter()
        .any(|token| token == "--help" || token == "-h")
    {
        return None;
    }
    let agent_op = args.args.first().map(String::as_str);
    if verb == "agents" && matches!(agent_op, Some("create" | "edit")) {
        // These local subcommands validate their own flag/value pairs, including values beginning with '-'.
        return None;
    }
    for token in &args.args {
        if !token.starts_with('-') || token == "-" {
            continue;
        }
        let long = token.split('=').next().unwrap_or(token);
        let known = match verb {
            "setup-token" => long == "--authorization-code",
            "agents" if agent_op == Some("delete") => token == "--yes",
            "agents" => long == "--setting-sources",
            // `--local` is this port's `update`→`install` bridge, not legacy's.
            "update" => long == "--local",
            "install" => long == "--force",
            _ => false,
        };
        if !known {
            return Some(commander_unknown_option(command, token));
        }
    }
    None
}

#[derive(Debug, Parser)]
#[command(
    name = "codeness",
    about = "Rust-native CLI with optional tools and incremental stream output",
    version = COMMANDER_VERSION_LINE.as_str(),
    // Legacy's `.version(..., '-v, --version', ...)` REPLACES commander's
    // default `-V, --version`, so `-V` is not a spelling the legacy CLI knows:
    // `-V -p hi` fails there with `error: unknown option '-V'` while `-v -p hi`
    // prints the version. clap's auto flag is `-V`-first, so it is disabled and
    // re-declared below with legacy's short.
    disable_version_flag = true,
    // Commander silently last-wins on a repeated non-collection option
    // (`--model a --model b` -> `b`, `-p -p` -> set). clap's default is a hard
    // `cannot be used multiple times` error, which rejected several thousand
    // real argv shapes legacy accepts. This is the Command-level switch for
    // `Arg::overrides_with(itself)`, and it is gated in clap's parser to the
    // `Set`/`SetTrue`/`SetFalse` arms only
    // (`clap_builder-4.6.7/src/parser/parser.rs:1209,1252,1273`), so the
    // `Append` list flags (`--add-dir`, `--allowed-tools`, `--mcp-config`,
    // `--plugin-dir`, `--tools`, `--disallowed-tools`) keep accumulating —
    // which is what legacy's variadic/collection options do.
    args_override_self = true,
    disable_help_subcommand = true
)]
pub struct Options {
    #[arg(
        short = 'p',
        long,
        help = "Print one response and exit; accepts piped input"
    )]
    pub print: bool,
    /// Debug mode with an optional category filter (`src/main.tsx:977`).
    ///
    /// Legacy declares `-d, --debug [filter]`, so the value is OPTIONAL and
    /// commander consumes a following non-option token as the filter (that
    /// greedy behaviour is why legacy carries workarounds for
    /// `--debug mcp serve`, `src/main.tsx:524`, and `--debug assistant`,
    /// `:689`). Legacy's own parser DISCARDS the value and always yields
    /// `true` (`:977-982`: "The actual filtering is handled in debug.ts by
    /// parsing process.argv"); the filter is re-read from raw argv by
    /// `getDebugFilter` (`src/utils/debug.ts:73-83`), which recognises ONLY the
    /// `--debug=<filter>` spelling. So `Some("")` means "flag present, no
    /// filter" and is what a consumer must test to reproduce legacy's boolean
    /// `options.debug` (`main.tsx:2506` telemetry, `:3078` `debug ||
    /// debugToStderr`).
    #[arg(
        short = 'd',
        long,
        value_name = "FILTER",
        num_args = 0..=1,
        default_missing_value = "",
        help = "Enable debug mode with optional category filtering (e.g., \"api,hooks\" or \"!1p,!file\")"
    )]
    pub debug: Option<String>,
    /// Send debug output to stderr instead of the debug log file
    /// (`src/main.tsx:982`, `--debug-to-stderr`).
    ///
    /// Legacy hides it (`hideHelp()`, same line): the measured `--help` output
    /// does not list it. `argParser(Boolean)` keeps it valueless.
    /// `src/utils/debug.ts:85-89` consumes it as `isDebugToStdErr()`, which both
    /// diverts `logForDebugging` (`:222-225`) and re-enables logging under
    /// `NODE_ENV=test` (`:105`).
    ///
    /// `-d2e` is an alias for this flag, but legacy rewrites it in argv BEFORE
    /// commander parses (`src/main.tsx:588-592`). clap parses the real argv, so
    /// that rewrite is `normalize_legacy_argv` below plus the ORCH call site.
    #[arg(
        long = "debug-to-stderr",
        hide = true,
        help = "Enable debug mode (to stderr)"
    )]
    pub debug_to_stderr: bool,
    /// Write debug logs to a specific file path; implicitly enables debug mode
    /// (`src/main.tsx:982`, `--debug-file <path>`).
    ///
    /// The path is a REQUIRED value. Legacy's parser returns `true` and
    /// re-reads the path from raw argv (`getDebugFilePath`,
    /// `src/utils/debug.ts:91-102`), which accepts both the space and the `=`
    /// spelling; its presence also makes `isDebugMode()` true (`:55`) and
    /// overrides the log target (`:230-236`). Carrying the path here removes the
    /// need for a second argv scan.
    #[arg(
        long = "debug-file",
        value_name = "PATH",
        help = "Write debug logs to a specific file path (implicitly enables debug mode)"
    )]
    pub debug_file: Option<PathBuf>,
    /// Deprecated MCP debug toggle, still listed in legacy `--help`
    /// (`src/main.tsx:982`).
    ///
    /// Honest gap: no consumer of `options.mcpDebug` was traced in `src/`
    /// (only the declaration plus the `mcpDebug` message type in
    /// `src/utils/log.ts:94,128,318`). Parsed here so the spelling stops being
    /// an "unexpected argument" error.
    #[arg(
        long = "mcp-debug",
        help = "[DEPRECATED. Use --debug instead] Enable MCP debug mode (shows MCP server errors)"
    )]
    pub mcp_debug: bool,
    /// Override the verbose-mode setting from config (`src/main.tsx:982`).
    ///
    /// Valueless boolean (`() => true`). Legacy feeds it three ways:
    /// `options.verbose ?? getGlobalConfig().verbose` (`main.tsx:1133`, and
    /// `:2936` for the interactive `AppState.verbose`, which is the transcript
    /// view toggle); forced `true` for an SDK URL when the flag is absent
    /// (`:1250-1253`); and the headless print path, where
    /// `--print --output-format=stream-json` REQUIRES `--verbose`
    /// (`src/cli/print.ts:787-793`) and `--output-format json` emits the full
    /// message array instead of only the final result (`:922-927`).
    /// ORCH: those effects live outside this file.
    #[arg(long, help = "Override verbose mode setting from config")]
    pub verbose: bool,
    #[arg(long)]
    pub api_format: Option<crate::config::ApiFormat>,
    /// Provider wire family: anthropic, openai, openai-responses, gemini, bedrock, vertex.
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
    #[arg(long)]
    pub base_url: Option<String>,
    #[arg(
        long,
        help = "Model or deployment ID accepted by your endpoint (e.g. Lab/Chat.v2)."
    )]
    pub model: Option<String>,
    /// `--fallback-model <model>` (`src/main.tsx:1012`, visible).
    ///
    /// Legacy help: `Enable automatic fallback to specified model when default
    /// model is overloaded (only works with --print)`. Consumed by the
    /// 529-to-other-model switch: `main.rs` validates it differs from
    /// `--model` (the `src/main.tsx:1343-1346` early refusal) and threads it
    /// into the turn loop, which switches the client's model when the retry
    /// loop reports `RetryFailure::ModelFallback` (`src/query.ts:894-946`).
    #[arg(
        long = "fallback-model",
        value_name = "MODEL",
        help = "Enable automatic fallback to specified model when default model is overloaded (only works with --print)"
    )]
    pub fallback_model: Option<String>,
    /// `--permission-prompt-tool <tool>` (`src/main.tsx:994`, hidden in legacy).
    ///
    /// MCP tool to use for permission prompts (only works with --print). The
    /// consumer is `tool_loop::dispatch_call_with_permission_prompt`; the
    /// decision path is `rust/permission_prompt.rs`.
    #[arg(long = "permission-prompt-tool", value_name = "TOOL", hide = true)]
    pub permission_prompt_tool: Option<String>,
    /// `--sdk-url <url>` (`src/main.tsx:3867`: `new Option('--sdk-url <url>',
    /// 'Use remote WebSocket endpoint for SDK I/O streaming (only with -p and
    /// stream-json format)').hideHelp()`).
    ///
    /// Hidden exactly like legacy (`.hideHelp()`); the help page must not list
    /// it. Read at `src/main.tsx:1227` and consumed by
    /// `src/cli/print.ts:5202-5232`'s `new RemoteIO(options.sdkUrl, …)`.
    ///
    /// Legacy's promotion is `if (sdkUrl)` — JavaScript truthiness, so an
    /// EMPTY value is falsy and behaves exactly like an absent flag
    /// ([`Options::sdk_url_enabled`]). The promotion itself is
    /// [`Options::apply_sdk_url_defaults`], applied by `main.rs` before
    /// `validation::validate` because `src/main.tsx:1836` runs on the
    /// post-promotion formats.
    ///
    /// The turn loop: `main.rs::run_sdk_remote` drives `RemoteIo`, so prompts
    /// arrive from the socket and every output frame leaves through the same
    /// socket (`OutputWriter::with_sink`). The `stdio` permission-prompt
    /// strategy is NOT wired end to end; a would-ask call under this flag
    /// refuses with `tool_loop::SDK_STDIO_PERMISSION_REFUSAL` rather than
    /// silently taking the no-terminal path.
    #[arg(long = "sdk-url", value_name = "URL", hide = true)]
    pub sdk_url: Option<String>,
    /// JSON object defining custom agents; explicit definitions override local sources.
    #[arg(long = "agents", value_name = "JSON")]
    pub agents_json: Option<String>,
    #[arg(long)]
    pub max_tokens: Option<u32>,
    #[arg(long, value_name = "TURNS", hide = true)]
    pub max_turns: Option<usize>,
    /// Spend ceiling for the run (`src/main.tsx:982-987`,
    /// `new Option('--max-budget-usd <amount>', '…(only works with --print)').argParser(...)`).
    ///
    /// Legacy's `argParser` is NOT `Number` — it is `Number(value)` followed by a
    /// membership throw, so the value that reaches `QueryEngine` is already known
    /// to be > 0 and the NaN/`<= 0` rejection happens at the PARSE layer
    /// (measured: `bun ./src/bootstrap-entry.ts --max-budget-usd 0 -p hi` exits 1
    /// from `main.tsx:985` before any session work, in both argv orders — see
    /// `.lane/probe/legacy-budget-parse.out`). It therefore lives in a
    /// `value_parser`, the same per-occurrence seam `parse_effort_value` uses for
    /// commander's D1 behaviour.
    ///
    /// Consumed by the turn loop (`main.rs`, which bails with
    /// `FailureKind::MaxBudgetUsd`'s exact sentence when accumulated spend reaches
    /// it). NOT yet consumed by `attachments::PromptTurnState::max_budget_usd`:
    /// `main.rs:6827` reaches the budget attachment arm through
    /// `inject_prompt_attachments`, which passes `PromptTurnState::default()`, so
    /// that field stays `None` and the arm yields nothing. This lane left it
    /// unfilled deliberately; the reason and the exact hunk are in the lane's
    /// own handoff (`.lane/next-site.md`), which is not merged with the branch.
    #[arg(
        long,
        value_name = "AMOUNT",
        help = "Maximum dollar amount to spend on API calls (only works with --print)",
        // Commander hands the NEXT token to the argParser even when it starts with
        // `-`: measured with legacy's verbatim declaration that `--max-budget-usd
        // -1 -p hi`, `--max-budget-usd -p hi` and `--max-budget-usd --verbose hi`
        // all reach the throw at `main.tsx:985` (so the value was `-1`, `-p`,
        // `--verbose`) rather than erroring as an unknown option. Without this clap
        // reports `UnknownArgument` for `-1` and never runs the parser — a
        // different message for the same argv.
        allow_hyphen_values = true,
        value_parser = parse_max_budget_usd
    )]
    pub max_budget_usd: Option<f64>,
    /// API-side task budget (`--task-budget <tokens>`, `src/main.tsx:988`,
    /// hidden).
    ///
    /// Legacy's argParser runs `Number(value)` and rejects unless the result is
    /// a positive integer (`--task-budget must be a positive integer`), so
    /// `1e3` and `0x10` are accepted while `1.5`, `0` and `abc` are not. The
    /// consumer is `RichOptions.task_budget` (`rust/api.rs`) via the turn loop's
    /// registry, and the request shape is `output_config.task_budget`
    /// (`configureTaskBudgetParams`, `claude.ts:484-507`).
    #[arg(
        long = "task-budget",
        value_name = "TOKENS",
        hide = true,
        allow_hyphen_values = true,
        value_parser = parse_task_budget
    )]
    pub task_budget: Option<u64>,
    /// Effort for this process: low, medium, high, xhigh, max, none, or auto.
    ///
    /// Rust extensions: none turns thinking off; auto ignores the saved level
    /// and leaves effort to the provider. Neither changes the saved setting.
    #[arg(long, value_name = "LEVEL", value_parser = parse_effort_value)]
    pub effort: Option<String>,
    /// Thinking mode (`src/main.tsx:994`,
    /// `new Option('--thinking <mode>', ...).argParser(String).choices(['enabled',
    /// 'adaptive', 'disabled']).hideHelp()`).
    ///
    /// `.choices()` is validated per OCCURRENCE by commander, exactly like
    /// `--effort`'s argParser, so the domain lives in a `value_parser` rather
    /// than only in `validation::validate` — see `parse_thinking_mode` for the D1
    /// reason. Unlike `--effort` this one is CASE-SENSITIVE in legacy (`.choices`
    /// is an exact match and there is no argParser normalisation):
    /// `--thinking ENABLED` is measured as a rejection.
    #[arg(
        long,
        value_name = "MODE",
        hide = true,
        value_parser = parse_thinking_mode
    )]
    pub thinking: Option<String>,

    /// Deprecated thinking budget, still declared and consumed by legacy
    /// (`src/main.tsx:982`, hidden from help). Commander uses `argParser(Number)`
    /// and performs NO domain validation, so `abc` parses as NaN and
    /// `0x10` as 16; `main.tsx:2479-2493` then treats `> 0` as a budget, exactly
    /// `0` as disabled, and every other Number (NaN/negative) as "leave the
    /// default config alone". Keeping the raw Number here preserves that
    /// three-way branch instead of collapsing it on the parser layer.
    #[arg(
        long = "max-thinking-tokens",
        value_name = "TOKENS",
        hide = true,
        // Commander hands the next token to `argParser(Number)` even when it
        // starts with `-`, so a NEGATIVE budget reaches the parser and is then
        // kept as a Number (legacy's session resolver treats every `<= 0` value
        // as "leave the default alone"). Measured on the real legacy CLI:
        // `-p --max-thinking-tokens -1` parses and boots, with no
        // `unknown option` error. Without this clap reports `unexpected argument
        // '-1' found` and the documented three-way branch is unreachable — which
        // is exactly what `max_thinking_tokens_uses_javascript_number_not_an_integer_domain`
        // below asserts, and it was failing before this line was added.
        allow_hyphen_values = true,
        help = "[DEPRECATED. Use --thinking instead for newer models] Maximum number of thinking tokens (only works with --print)",
        value_parser = parse_max_thinking_tokens
    )]
    pub max_thinking_tokens: Option<f64>,
    #[arg(long, value_enum, default_value_t)]
    pub output_format: OutputFormat,
    #[arg(long, value_enum, default_value_t)]
    pub input_format: InputFormat,
    #[arg(long)]
    pub json_schema: Option<String>,
    #[arg(long)]
    pub include_hook_events: bool,
    /// Explicit local process hook configuration (JSON).
    #[arg(long = "hooks-config", value_name = "PATH")]
    pub hooks_config: Option<PathBuf>,
    /// Setting sources to load (user,project,local); absent means defaults.
    #[arg(long = "setting-sources", value_name = "SOURCES")]
    pub setting_sources: Option<String>,
    #[arg(long)]
    pub include_partial_messages: bool,
    #[arg(long)]
    pub replay_user_messages: bool,
    #[arg(long)]
    pub settings: Option<String>,
    /// Explicit UI-language override (`--locale ja`).
    ///
    /// Hidden so the legacy `--help` page keeps its measured bytes: this is a
    /// Rust extension with no legacy spelling. Precedence is flag >
    /// `CODENESS_LANG`/`CODENESS_LOCALE` > persisted `uiLanguage` > system >
    /// English. Machine-readable output never consults translations.
    #[arg(long, value_name = "LOCALE", hide = true)]
    pub locale: Option<String>,
    /// Legacy's row is
    /// `--permission-mode <mode>  Permission mode to use for the session
    /// (choices: "acceptEdits", "bypassPermissions", "default", "dontAsk", "plan")`
    /// (`src/main.tsx:994`, captured in `tests/golden/fast100/legacy_help.txt:43`).
    /// Before this declaration the expanded page (`--help-all`, the only clap
    /// surface left after `--help` became legacy's static page) printed a bare
    /// `--permission-mode <PERMISSION_MODE>` with no description. The five
    /// choices are spelled out here rather than derived because `auto` is
    /// deliberately absent from the advertised domain: it is this port's
    /// internal classifier spelling (`src/types/permissions.ts:16-38` gates it
    /// behind `TRANSCRIPT_CLASSIFIER`, measured false), accepted only because
    /// `swarm/teammate.rs` pushes it, and refused by the approval-engine gate.
    #[arg(
        long,
        alias = "permissionMode",
        value_name = "mode",
        help = "Permission mode to use for the session (choices: \"acceptEdits\", \"bypassPermissions\", \"default\", \"dontAsk\", \"plan\")",
        value_parser = parse_permission_mode
    )]
    pub permission_mode: Option<PermissionMode>,
    /// Bypass all permission checks (`src/main.tsx:982`). Commander coerces it
    /// with `() => true`, so it is valueless and must not swallow the next
    /// token. Legacy gives it the HIGHEST precedence in mode resolution:
    /// `permissionSetup.ts:725-727` pushes `bypassPermissions` into
    /// `orderedModes` before the explicit `--permission-mode`, so when both are
    /// passed the bypass wins.
    ///
    /// This flag also has a second, non-mode consumer: `swarm/teammate.rs:540`
    /// spawns teammate children with it, so until it parsed, a bypass-inherited
    /// teammate died on `unexpected argument` at its own clap boundary.
    /// `help =` carries legacy's exact string (main.tsx:982); the doc comment is
    /// rustdoc-only, because clap renders the explicit help over the doc line.
    #[arg(
        long,
        help = "Bypass all permission checks. Recommended only for sandboxes with no internet access."
    )]
    pub dangerously_skip_permissions: bool,
    /// Advertise bypass as an option without enabling it (`src/main.tsx:982`,
    /// `--allow-dangerously-skip-permissions`). It never changes the resolved
    /// mode; it feeds only `isBypassPermissionsModeAvailable`
    /// (`permissionSetup.ts:939-943`), which decides whether shift-tabbing can
    /// REACH bypass mode interactively. `help =` carries legacy's exact string
    /// (main.tsx:982, same declaration line); rustdoc-only commentary above.
    #[arg(
        long,
        help = "Enable bypassing all permission checks as an option, without it being enabled by default. Recommended only for sandboxes with no internet access."
    )]
    pub allow_dangerously_skip_permissions: bool,
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "")]
    pub resume: Option<String>,
    #[arg(long)]
    pub fork_session: bool,
    #[arg(long)]
    pub session_id: Option<String>,
    /// Explicitly import one legacy JSONL transcript into the Rust-native store.
    #[arg(long = "migrate-session", value_name = "JSONL")]
    pub migrate_session: Option<PathBuf>,
    /// Rewind a Rust-native session to this message count before the next request.
    #[arg(long = "rewind-to", value_name = "MESSAGE_COUNT")]
    pub rewind_to: Option<usize>,
    #[arg(long)]
    pub no_session_persistence: bool,
    /// Render the assembled system prompt and exit without contacting a provider.
    #[arg(long = "dump-system-prompt")]
    pub dump_system_prompt: bool,
    #[arg(long = "system-prompt")]
    pub system_prompt: Option<String>,
    #[arg(long = "system-prompt-file", hide = true)]
    pub system_prompt_file: Option<PathBuf>,
    #[arg(long = "append-system-prompt")]
    pub append_system_prompt: Option<String>,
    #[arg(long = "append-system-prompt-file", hide = true)]
    pub append_system_prompt_file: Option<PathBuf>,
    /// `--mcp-config <configs...>` — MCP servers from JSON files **or strings**,
    /// exactly as legacy declares it (`src/main.tsx:994` `--mcp-config
    /// <configs...>` with the help `Load MCP servers from JSON files or strings
    /// (space-separated)`, reproduced verbatim in `legacy-help-short.txt:37`).
    ///
    /// The value type is `String`, NOT `PathBuf`: legacy's parser tries
    /// `safeParseJSON(configItem)` FIRST and only falls back to a filesystem path
    /// when that yields a falsy value (`main.tsx:1430-1457`). Typing this as
    /// `PathBuf` did not itself reject inline JSON at the clap layer (measured:
    /// `--mcp-config '{"mcpServers":{…}}'` parses), but it forced every downstream
    /// consumer to treat the value as a path — `main.rs`'s discovery loop fed it
    /// straight to `mcp::load_server_configs`, so the JSON text became a filename
    /// and the run died with `could not read MCP config
    /// {mcpServers:{x:{command:python}}}: … (os error 123)`. That was the live
    /// bug: `mcp-config` inline JSON never worked on this CLI.
    ///
    /// Discrimination lives in `mcp::mcp_config_item_document`, which reproduces
    /// legacy's JSON-first rule including its `if (parsedJson)` truthiness
    /// quirk (`null`/`0`/`false`/`""` are valid JSON but falsy, so they are read
    /// as paths).
    #[arg(
        long,
        value_name = "CONFIGS",
        num_args = 1..,
        action = clap::ArgAction::Append,
        help = "Load MCP servers from JSON files or strings (space-separated)"
    )]
    pub mcp_config: Vec<String>,
    /// Only use MCP servers from `--mcp-config`, ignoring every auto-discovered
    /// source (project `.mcp.json`, user settings, plugins, claude.ai proxies).
    ///
    /// Legacy declares it as a valueless boolean (`src/main.tsx:1006`) and
    /// honours it at two sites: the auto-discovery call is short-circuited to an
    /// empty config (`main.tsx:1815`, strict-or-bare yields empty servers) and
    /// the claude.ai proxy fetch is skipped (`main.tsx:1790`). `--mcp-config`
    /// servers survive because legacy spreads `dynamicMcpConfig` onto the result
    /// separately, so this flag gates discovery only, never the explicit list.
    /// `help =` carries legacy's exact string (main.tsx:1006); the doc comment is
    /// for rustdoc only (clap prefers an explicit help= over the doc line).
    #[arg(
        long,
        help = "Only use MCP servers from --mcp-config, ignoring all other MCP configurations"
    )]
    pub strict_mcp_config: bool,
    /// How to resolve MCP tool names when two servers expose the same public
    /// name (`--mcp-tool-prefix always|auto|never`).
    ///
    /// This is a Rust-native extension (the legacy CLI has no such flag), so it
    /// is `hide`-den from `--help`: the top-level help must stay byte-identical
    /// to `tests/golden/differential/legacy_help.stdout.txt` (see the
    /// `rust_help_matches_legacy` parity test). It still parses, and the
    /// qualifying behaviour it controls is documented on
    /// [`crate::mcp::McpToolPrefix`].
    ///
    /// * `auto` (default) — non-colliding tools keep their bare
    ///   `mcp__{server}__{tool}` name; every tool in a cross-server collision
    ///   gets its server's unique qualifier (`my_srv`, `my_srv_2`, …) so both
    ///   stay addressable. A one-server session never changes a name.
    /// * `always` — apply the unique qualifier to every tool of a server whose
    ///   normalized prefix is shared with another server.
    /// * `never` — historical first-wins: the loser is dropped (cross-server
    ///   collisions warn).
    #[arg(
        long = "mcp-tool-prefix",
        value_name = "MODE",
        value_enum,
        default_value = "auto",
        hide = true
    )]
    pub mcp_tool_prefix: mcp::McpToolPrefix,
    #[arg(long, value_name = "DIR", action = clap::ArgAction::Append)]
    pub plugin_dir: Vec<PathBuf>,
    #[arg(long, value_name = "DIR", num_args = 1.., action = clap::ArgAction::Append)]
    pub add_dir: Vec<PathBuf>,
    /// Restrict the available tools (`--tools <tools...>`).
    ///
    /// Legacy declares this VARIADIC (`src/main.tsx:994`
    /// `.option('--tools <tools...>')`), so every bare word after the flag is a
    /// tool name, not the prompt: commander stops only at the next token that
    /// starts an option. Measured on the real binaries (legacy through `cmd /c`,
    /// which preserves an empty argv element that PowerShell 5.1 silently drops):
    ///   `--tools Bash Edit Read -p hi` -> tools `Bash`, `Edit`, `Read`
    ///   `--tools ""`                   -> tools `[""]`, which DENIES EVERYTHING
    ///   `--tools` with no value        -> "option '--tools <tools...>' argument
    ///     missing", so a value is required but may be empty
    /// The empty-string form is the documented "disable all tools" switch (same
    /// help text) and it works because legacy gates on the RAW array length, not
    /// the parsed one (`permissionSetup.ts:902`
    /// `baseToolsCli && baseToolsCli.length > 0`), while the tokenizer skips empty
    /// strings (`:822` `if (!toolString) continue`). So `[""]` is a non-empty raw
    /// list that parses to an EMPTY base set and therefore denies the whole
    /// preset. The consumer must test `is_empty()` on THIS vec to decide whether
    /// the feature fired at all; splitting/normalizing it is
    /// `permissions::parse_base_tools_from_cli`'s job.
    ///
    /// Deliberately NOT given a `value_delimiter`: commander does no comma
    /// splitting (`--tools <tools...>` receives the raw strings), and legacy's
    /// own comma handling is the character walker at `:813-870`, which knows that
    /// `,` and ` ` are not separators inside `(...)`. A clap delimiter would
    /// pre-split `Bash(a, b)` into `Bash(a` + `b)` before that walker ever saw
    /// it, so the paren rule would be lost at the layer above the one that
    /// implements it.
    #[arg(
        long,
        value_name = "TOOLS",
        num_args = 1..,
        action = clap::ArgAction::Append
    )]
    pub tools: Vec<String>,
    /// Tools to pre-approve (`--allowedTools, --allowed-tools <tools...>`).
    ///
    /// Legacy declares this VARIADIC (`src/main.tsx:994`
    /// `.option('--allowedTools, --allowed-tools <tools...>', ...)`), so every
    /// bare word after the flag is a tool name and commander stops only at the
    /// next option-looking token. Repeating the flag accumulates (measured on
    /// commander 13.1.0: `--allowedTools A --allowedTools B` -> `[A, B]`).
    ///
    /// The raw strings are kept here on purpose. Commander performs NO
    /// comma/space splitting at the option layer; legacy's own parser is the
    /// character walker `parseToolListFromCLI` (`permissionSetup.ts:813-870`),
    /// which splits on both `,` and ` ` but NOT inside `(...)`. A clap
    /// `value_delimiter = ','` would pre-split `Bash(a, b)` into `Bash(a` +
    /// `b)` and would miss the documented space-separated form
    /// (`"Bash(git:*) Edit"`). Consumers must call `allowed_tool_rules()` to
    /// get the same list legacy derives.
    #[arg(
        long = "allowed-tools",
        visible_alias = "allowedTools",
        value_name = "TOOLS",
        num_args = 1..,
        action = clap::ArgAction::Append,
        help = "Comma or space-separated list of tool names to allow (e.g. \"Bash(git:*) Edit\")"
    )]
    pub allowed_tools: Vec<String>,
    /// Tools to deny (`--disallowedTools, --disallowed-tools <tools...>`),
    /// declared exactly like `--allowed-tools` in legacy (`src/main.tsx:994`).
    /// Raw for the same reason; use `disallowed_tool_rules()` to consume it.
    #[arg(
        long = "disallowed-tools",
        visible_alias = "disallowedTools",
        value_name = "TOOLS",
        num_args = 1..,
        action = clap::ArgAction::Append,
        help = "Comma or space-separated list of tool names to deny (e.g. \"Bash(git:*) Edit\")"
    )]
    pub disallowed_tools: Vec<String>,
    /// File resources to download at startup (`--file <specs...>`,
    /// `src/main.tsx:1012`, visible).
    ///
    /// Legacy declares this VARIADIC, and each spec is
    /// `file_id:relative_path` (`filesApi.ts:722-748`); repeating the flag
    /// accumulates. The consumer is `files_api::plan_file_download`
    /// (`src/main.tsx:1311-1335`), called from `main.rs` before the run's
    /// output mode is chosen.
    #[arg(
        long = "file",
        value_name = "SPECS",
        num_args = 1..,
        action = clap::ArgAction::Append,
        help = "File resources to download at startup. Format: file_id:relative_path (e.g., --file file_abc:doc.txt file_def:img.png)"
    )]
    pub file: Vec<String>,
    /// `--agent <agent>` (`src/main.tsx:1006`, visible).
    ///
    /// NOT the same option as `--agents <json>` above: that one takes a JSON
    /// object of custom agent definitions, this one names a single agent for the
    /// session and overrides the `agent` setting.
    ///
    /// `--sdk-url <url>` GRADUATED in round 143 (lane r143-sdkurl).
    ///
    /// The flag is declared above (hidden, like legacy's `.hideHelp()`), and
    /// its consumer now exists: `main.rs::run_sdk_remote` drives
    /// `structured_io::RemoteIo` over `remote_transport::WebSocketTransport`,
    /// and `output.rs::OutputWriter` carries an injectable sink
    /// (`OutputWriter::with_sink`) so every init/assistant/result frame leaves
    /// through the socket instead of the local stdout. The decision layer
    /// (`print_io::PrintIoPlan::decide`) and the sdk-url promotion
    /// (`Options::apply_sdk_url_defaults`) are exercised before validation,
    /// matching `src/main.tsx:1242-1257` then `:1836-1842`.
    ///
    /// One sub-behavior remains deliberately unwired: the forced `'stdio'`
    /// permission-prompt strategy (`print.ts:801-806`, `:4273-4275`). A
    /// would-ask tool call under an SDK URL refuses with
    /// `tool_loop::SDK_STDIO_PERMISSION_REFUSAL` rather than silently taking
    /// the no-terminal path. That refusal is pinned by
    /// `tests/sdk_url_fixture.rs` and is the recovery condition for the
    /// remaining work.
    ///
    /// The other flags below graduated in earlier rounds (`--fallback-model`,
    /// `--file`, `--prefill`, `--permission-prompt-tool`, `--no-chrome`, …);
    /// their rejection rows were deleted rather than relaxed.
    ///
    /// The other flags below were NOT in that guard (they are named nowhere in
    /// `tests/` outside this lane's own file), so wiring their parse is a pure
    /// parity gain with no policy to violate.
    ///
    /// `--fallback-model` graduated in the r92-fallback-model lane: the flag
    /// is declared next to `--model`, `main.rs` refuses an identical fallback
    /// with legacy's `src/main.tsx:1343-1346` sentence before credentials, and
    /// the turn loop switches the client's model when the transport reports
    /// the counted third 529 (`src/query.ts:894-946`). Its rejection row is
    /// deleted rather than relaxed.
    ///
    /// `--file` graduated too (lanes r92-files + orchestrator wiring): the flag
    /// is declared above and `main.rs` calls `files_api::plan_file_download`
    /// before either output mode runs. Its rejection row is deleted rather than
    /// relaxed.
    ///
    /// `--prefill` was the eighth row of that table until lane r92-prefill ported
    /// its consumer: the flag is declared below, `main.rs` hands the value to
    /// `tty::run_with_plugins_and_models`, and `run_tui` seeds the prompt editor
    /// through `tty::prefill_input` (legacy's truthiness gate at
    /// `src/main.tsx:1114-1116` plus `consumeEarlyInput`'s trim at
    /// `src/utils/earlyInput.ts:166-170`). Its rejection row is deleted rather
    /// than relaxed.
    ///
    /// `--ide` graduated in Round 13 lane 3: the `sse-ide`/`ws-ide` transports
    /// are now implemented in `rust/mcp.rs` (delegating to the existing
    /// `SseMcpClient` / `WsMcpClient` with legacy's bespoke header policy,
    /// `client.ts:674-730`), and `main.rs` consumes the flag by injecting the
    /// single detected IDE through the same `connect_startup_servers`
    /// machinery (`useIDEIntegration.tsx:43-50`). Its rejection row is deleted
    /// rather than relaxed.
    #[arg(
        long = "agent",
        value_name = "AGENT",
        help = "Agent for the current session. Overrides the 'agent' setting."
    )]
    pub agent: Option<String>,
    /// `--ide` (`src/main.tsx:3082` `autoConnectIdeFlag`,
    /// `src/hooks/useIDEIntegration.tsx:24-73`): a valueless boolean that
    /// enables startup auto-connect to the single detected IDE.
    #[arg(
        long = "ide",
        help = "Automatically connect to the detected IDE on startup"
    )]
    pub ide: bool,
    /// `-n, --name <name>` (`src/main.tsx:1006`, visible).
    #[arg(
        short = 'n',
        long = "name",
        value_name = "NAME",
        help = "Set a display name for this session (shown in /resume and terminal title)"
    )]
    pub session_name: Option<String>,
    /// `--betas <betas...>` (`src/main.tsx:1006`, visible, VARIADIC).
    ///
    /// Variadic with no clap `value_delimiter` for the same reason as `--tools`:
    /// commander hands the raw strings over, so `--betas a b` is two entries and
    /// the flag stops at the next option-looking token.
    #[arg(
        long = "betas",
        value_name = "BETAS",
        num_args = 1..,
        action = clap::ArgAction::Append,
        help = "Beta headers to include in API requests (API key users only)"
    )]
    pub betas: Vec<String>,
    /// `--file <specs...>` (`src/main.tsx:1012`, visible, VARIADIC): declared in
    /// the tool-list block above; the consumer is `main.rs`'s
    /// `files_api::plan_file_download` call.
    /// `--resume-session-at <message id>` (`src/main.tsx:997`, hidden).
    ///
    /// `--prefill <text>` (`src/main.tsx:994`, hidden): pre-fill the prompt input
    /// without submitting it. Legacy only seeds a TRUTHY value
    /// (`src/main.tsx:1114-1116`), and `consumeEarlyInput` trims what it reads
    /// (`src/utils/earlyInput.ts:166-170`), so `--prefill ""` and a
    /// whitespace-only value both leave the editor empty. The consumer is
    /// `tty::prefill_input` / `InteractiveState::seed_prefill`, called by
    /// `run_tui` before the first paint; `main.rs` threads the value through
    /// `tty::run_with_plugins_and_models`. Hidden here exactly as in legacy.
    #[arg(long = "prefill", value_name = "TEXT", hide = true)]
    pub prefill: Option<String>,
    #[arg(long = "resume-session-at", value_name = "MESSAGE_ID", hide = true)]
    pub resume_session_at: Option<String>,
    /// `--rewind-files <user-message-id>` (`src/main.tsx:997`, hidden).
    #[arg(long = "rewind-files", value_name = "MESSAGE_ID", hide = true)]
    pub rewind_files: Option<String>,
    /// `--workload <tag>` (`src/main.tsx:1006`, hidden): billing attribution tag.
    #[arg(long = "workload", value_name = "TAG", hide = true)]
    pub workload: Option<String>,
    /// `--enable-auth-status` (`src/main.tsx:994`, hidden, `.default(false)`).
    #[arg(long = "enable-auth-status", hide = true)]
    pub enable_auth_status: bool,
    /// `--init` / `--init-only` / `--maintenance` (`src/main.tsx:982`, all hidden):
    /// the Setup/SessionStart hook triggers.
    ///
    /// Three separate valueless booleans, kept distinct here because legacy keeps
    /// them distinct (they select different hook triggers; `--init-only` also
    /// exits after SessionStart:startup).
    #[arg(long = "init", hide = true)]
    pub init: bool,
    #[arg(long = "init-only", hide = true)]
    pub init_only: bool,
    #[arg(long = "maintenance", hide = true)]
    pub maintenance: bool,
    /// `--handle-uri <url>` (`src/main.tsx:653-666`, hidden): the OS protocol
    /// handler entry. Legacy scans `process.argv.indexOf('--handle-uri')` in
    /// `main.tsx` before full init; `main.rs`'s fast path scans argv and calls
    /// `deep_link::handle_uri_from_argv`, so this declaration only teaches clap
    /// the flag (and gives a missing-value error when no URI follows).
    #[arg(long = "handle-uri", value_name = "URL", hide = true)]
    pub handle_uri: Option<String>,
    /// The deep-link trampoline handshake (`src/main.tsx:994-997`, all hidden).
    ///
    /// `--deep-link-last-fetch`'s argParser is
    /// `v => { const n = Number(v); return Number.isFinite(n) ? n : undefined }`,
    /// so a non-finite value is NOT an error there — it collapses to `undefined`.
    /// `f64::NAN` is this port's encoding of that "present but no usable number",
    /// and a consumer must test `is_nan()` to reproduce legacy's absence check.
    #[arg(long = "deep-link-origin", hide = true)]
    pub deep_link_origin: bool,
    #[arg(long = "deep-link-repo", value_name = "SLUG", hide = true)]
    pub deep_link_repo: Option<String>,
    #[arg(
        long = "deep-link-last-fetch",
        value_name = "MS",
        hide = true,
        allow_hyphen_values = true,
        value_parser = parse_deep_link_last_fetch
    )]
    pub deep_link_last_fetch: Option<f64>,
    /// `--from-pr [value]` (`src/main.tsx:997`, visible, OPTIONAL value).
    ///
    /// `value => value || true`, exactly like `-r/--resume`: a bare `--from-pr`
    /// means "open the interactive picker" and is carried as `Some("")`.
    #[arg(
        long = "from-pr",
        value_name = "PR",
        num_args = 0..=1,
        default_missing_value = "",
        help = "Resume a session linked to a PR by PR number/URL, or open interactive picker with optional search term"
    )]
    pub from_pr: Option<String>,
    /// `--teleport [session]` (`src/main.tsx:3870`, hidden, OPTIONAL value).
    #[arg(
        long = "teleport",
        value_name = "SESSION",
        num_args = 0..=1,
        default_missing_value = "",
        hide = true
    )]
    pub teleport: Option<String>,
    /// Teammate identity flags (`src/main.tsx:3857-3864`, all hidden).
    ///
    /// Legacy sets these on the child's argv when a leader spawns a tmux
    /// teammate, which is why they parse but stay undocumented: a spawned child
    /// that rejects them dies at its own clap boundary.
    #[arg(long = "agent-id", value_name = "ID", hide = true)]
    pub agent_id: Option<String>,
    #[arg(long = "agent-name", value_name = "NAME", hide = true)]
    pub agent_name: Option<String>,
    #[arg(long = "team-name", value_name = "NAME", hide = true)]
    pub team_name: Option<String>,
    #[arg(long = "agent-color", value_name = "COLOR", hide = true)]
    pub agent_color: Option<String>,
    #[arg(long = "agent-type", value_name = "TYPE", hide = true)]
    pub agent_type: Option<String>,
    #[arg(long = "parent-session-id", value_name = "ID", hide = true)]
    pub parent_session_id: Option<String>,
    #[arg(long = "plan-mode-required", hide = true)]
    pub plan_mode_required: bool,
    /// `--teammate-mode <mode>` (`src/main.tsx:3863`, hidden, `.choices(...)`).
    ///
    /// Case-sensitive exact match, like `--thinking`: legacy has no argParser on
    /// this option, so only the three literals are admissible. Measured on the
    /// real binary — `--teammate-mode VAL` exits 1 with
    /// `Allowed choices are auto, tmux, in-process.`
    #[arg(
        long = "teammate-mode",
        value_name = "MODE",
        hide = true,
        value_parser = parse_teammate_mode
    )]
    pub teammate_mode: Option<String>,
    #[arg(long)]
    pub bare: bool,
    /// `--import-legacy-providers` (BLOCKERS B5, Option B): explicitly copy
    /// provider profiles from the legacy `~/.doge` home (or `--from <dir>`)
    /// into `~/.codeness/config.json` and provider keys into
    /// `~/.codeness/.credentials.json` (0600). Legacy files are never touched.
    /// `apiKeyHelper` and `primaryApiKey` are never imported (B12 guard-wins).
    /// This is a Rust-invented surface: legacy has no such flag — its only
    /// provider surface is `/provider [info|use|add|rename|remove]`
    /// (`src/commands/provider/provider.ts:128`).
    ///
    /// Refused when `CODENESS_CONFIG_DIR` is pinned (isolated home) unless
    /// `--from <legacy-dir>` is also given, matching the isolated-home guard
    /// in `config.rs::doge_root`.
    #[arg(
        long = "import-legacy-providers",
        help = "Import provider profiles/keys from the legacy ~/.doge home into ~/.codeness (explicit; legacy files untouched)"
    )]
    pub import_legacy_providers: bool,
    /// Explicit legacy source directory for `--import-legacy-providers`
    /// (the `--from` path). Also the only form allowed when
    /// `CODENESS_CONFIG_DIR` is pinned.
    #[arg(long = "from", value_name = "DIR")]
    pub import_legacy_from: Option<PathBuf>,
    /// Skip the interactive confirmation for `--import-legacy-providers`
    /// (for scripts).
    #[arg(long = "yes", alias = "y")]
    pub import_legacy_yes: bool,
    /// `--disable-slash-commands` (`src/main.tsx:1012`, visible): disable all
    /// skills. Legacy coerces it with `() => true` (valueless), then filters
    /// the command list to nothing at three sites: the headless command list
    /// (`:2627-2628`), the REPL memo (`src/screens/REPL.tsx:868-869`), and the
    /// `ResumeConversation` pass-through (`:297`). A `/name` that looks like a
    /// command then falls to legacy's unknown-skill path
    /// (`processSlashCommand.tsx:333`); a non-command-looking input (a path)
    /// still reaches the model as a prompt.
    ///
    /// The consumer is the slash surface itself: [`crate::slash`] reads
    /// [`crate::commands::slash_disable_slash_commands`] (installed by
    /// `main.rs` from this flag) and, while it is set, advertises no command
    /// (suggestions and listings are empty) and resolves no built-in or
    /// dynamic command. `help =` carries legacy's exact string
    /// (`Disable all skills`, `main.tsx:1012`); rustdoc-only commentary above.
    #[arg(long = "disable-slash-commands", help = "Disable all skills")]
    pub disable_slash_commands: bool,
    /// `--chrome` (`src/main.tsx:1012`, "Enable Claude in Chrome integration").
    ///
    /// The reader is `main.rs::resolve_chrome_startup`, which evaluates the
    /// explicit gate, the claude.ai subscriber check, and the auto-enable gate,
    /// then runs the r136 setup composition. `SlashState.chrome_flag` carries
    /// the same value to `/chrome` and the swarm forwarders.
    #[arg(long, help = "Enable Claude in Chrome integration")]
    pub chrome: bool,
    /// `--no-chrome` (`src/main.tsx:1012`, "Disable Claude in Chrome
    /// integration"). Its legacy readers are
    /// `useChromeExtensionNotification`'s `getChromeFlag()` early-return
    /// (`src/hooks/useChromeExtensionNotification.tsx:11`), the explicit flag
    /// value carried in `src/bootstrap/state.ts:128,352`, the startup hook
    /// (`main.tsx:1536`), and the two swarm forwarders
    /// (`src/tools/shared/spawnMultiAgent.ts:251-256`,
    /// `src/utils/swarm/spawnUtils.ts:80-85`).
    ///
    /// It vetoes the EXPLICIT enable only (`setup.ts:49-51`); legacy's
    /// `shouldAutoEnableClaudeInChrome` never reads the override, and
    /// `main.tsx:1538` still evaluates auto-enable when explicit is false. The
    /// startup hook preserves that order. The mutual-exclusion check below is
    /// legacy's own (`--chrome` and `--no-chrome` are the two arms of one flag).
    // Legacy declares `--chrome` and `--no-chrome` as two independent boolean
    // options (`src/main.tsx:1012`); it has no conflict declaration, so
    // `--chrome --no-chrome -p hi` parses and proceeds. clap's `conflicts_with`
    // added an upfront rc-1 refusal legacy never emits (cli-020), so it is
    // dropped. `main.rs::resolve_chrome_startup` already evaluates both flags;
    // the measured legacy priority is recorded there.
    #[arg(long = "no-chrome")]
    pub no_chrome: bool,
    #[arg(long)]
    pub bg: bool,
    #[arg(long)]
    pub background: bool,
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    pub remote: Option<String>,
    #[arg(long)]
    pub daemon_worker: bool,
    #[arg(long)]
    pub update: bool,
    #[arg(long)]
    pub upgrade: bool,
    #[arg(short = 'w', long, num_args = 0..=1, default_missing_value = "")]
    pub worktree: Option<String>,
    /// `--tmux` (`src/main.tsx:3818`), a BOOLEAN option whose help text merely
    /// advertises the `--tmux=classic` spelling ("use --tmux=classic for
    /// traditional tmux").
    ///
    /// It must stay value-less here. Commander accepts `--name=value` only for
    /// required/optional options (`commander/lib/command.js:1802-1808`), so
    /// `--tmux=classic` is measured as `error: unknown option
    /// '--tmux=classic'` rc 1 — never `--tmux` with a value. Declaring
    /// `Option<String>` here would silently accept a spelling legacy refuses,
    /// and would send a bare `--tmux=classic` into the
    /// `--tmux requires --worktree` path. `cli_args::parse_with_explicit`
    /// reshapes clap's TooManyValues for exactly this flag into commander's
    /// sentence, and `bootstrap::classify` routes the spelling to the parser
    /// rather than to the worktree fast path.
    #[arg(long)]
    pub tmux: bool,
    /// `--advisor <model>` (`src/main.tsx:3819-3821`), the REQUIRED-value
    /// startup flag for the server-side advisor tool.
    ///
    /// Legacy registers it only when `canUserConfigureAdvisor()` is true —
    /// `isAdvisorEnabled() && tengu_sage_compass.canUserConfigure`
    /// (`src/utils/advisor.ts:60-73`) — and hides it from `--help`
    /// (`.hideHelp()`), so `hide = true` here and nothing in the help page
    /// changes. The gate is not static (it is an environment stand-in), so the
    /// option is always declared and the gate is enforced where the value is
    /// applied: [`crate::commands::apply_advisor_flag`] refuses a supplied
    /// value with legacy's commander sentence `error: unknown option
    /// '--advisor'`, which is what an unregistered option produces.
    ///
    /// `value_name = "model"` keeps clap's diagnostics and help spelling
    /// legacy's `<model>` instead of the usual upper-case placeholder.
    ///
    /// `allow_hyphen_values` is measured, not stylistic: commander's scanner
    /// hands a required option the NEXT token whatever it looks like, so
    /// legacy's `--advisor --model x` parses `advisor = "--model"` and then
    /// rejects it as an advisor (`error: option ...` never fires). Without the
    /// attribute clap reports `UnknownArgument` for the token and the same argv
    /// takes a different path. `--max-budget-usd` carries the identical note
    /// for the same commander rule.
    ///
    /// An explicitly EMPTY value (`--advisor=` or `--advisor ""`) parses as
    /// `Some("")` — measured on commander 13.1.0 with legacy's exact
    /// declaration. That is not "absent": legacy's `if (advisorOption)` is
    /// falsy for it, so the run gets no advisor at all and does not fall back
    /// to the persisted setting (`"" ?? settings` is `""`). The apply helper
    /// keeps the distinction.
    #[arg(
        long,
        value_name = "model",
        hide = true,
        allow_hyphen_values = true,
        help = "Enable the server-side advisor tool with the specified model (alias or full ID)."
    )]
    pub advisor: Option<String>,
    /// Print the version and exit (`src/main.tsx:3814`,
    /// `.version(\`${MACRO.VERSION} (Claude Code)\`, '-v, --version', ...)`.
    ///
    /// This REPLACES clap's auto `--version` flag (see `disable_version_flag` on
    /// the struct) so the short is legacy's lowercase `-v` and NOT clap's
    /// uppercase `-V`: measured against commander 13.1.0 with legacy's exact
    /// declaration, `-v -p hi` prints the version and `-V -p hi` dies with
    /// `error: unknown option '-V'`, which is the reverse of what this CLI did
    /// before (`-v` rejected, `-V` accepted and printing). Declared as
    /// `Option<bool>` rather than `bool` on purpose: a `bool` field with
    /// `ArgAction::Version` is treated as required by clap and every unrelated
    /// argv then fails with `the following required argument was not provided:
    /// version_flag` (probed in an isolated crate before touching this one).
    ///
    /// The bare-argv form (`codeness -v`, `codeness --version`, `codeness -V`) never
    /// reaches clap at all: `bootstrap::classify` short-circuits it to
    /// `bootstrap::version_line()`, mirroring legacy's zero-import fast path at
    /// `src/entrypoints/cli.tsx:40` — which is also why legacy's two version
    /// labels differ from each other (`(CodeNess Legacy)` bare, `(Claude Code)`
    /// with any other argv).
    #[arg(
        short = 'v',
        long = "version",
        action = ArgAction::Version,
        help = "Output the version number"
    )]
    pub version: Option<bool>,
    /// The prompt, as ONE positional (`src/main.tsx:974`
    /// `.argument('[prompt]', 'Your prompt', String)`).
    ///
    /// `trailing_var_arg` is deliberately NOT set, and that is measured, not
    /// inferred. Probed against the real legacy CLI on 2026-10-18
    /// (`.tmp-cliargs-parity/probe.ps1`), commander keeps parsing options that
    /// appear AFTER a positional: `-p hi --totally-unknown-flag` and
    /// `hi --totally-unknown-flag` both fail with
    /// `error: unknown option '--totally-unknown-flag'`, and
    /// `-p hi --permission-mode bogus` / `-p hi --max-budget-usd abc` still reach
    /// those flags' own argParser errors. With `trailing_var_arg` clap instead
    /// swallowed the flag text into the prompt, so a misspelled option after the
    /// prompt silently became part of the model's input.
    ///
    /// `num_args = 0..=1` matches the same probe's other half: two bare words
    /// (`hello there`, and `-p hello there`) are rejected by legacy with
    /// `error: too many arguments. Expected 1 argument but got 2.`, so a prompt
    /// is at most one argv element -- a multi-word prompt arrives quoted as one
    /// argument, which is what every fixture in `tests/` already does.
    ///
    /// This used to read `num_args = 1`, with the same claim attached, and the
    /// claim was false: on a `Vec` positional clap applies `num_args` PER
    /// OCCURRENCE, so two bare words appended two elements and
    /// `codeness hello there` booted the TUI where legacy exits 1. Measured
    /// against the real legacy binary and reproduced on this one on 2026-10-23
    /// (`.audit-reports/cli-surface-audit-r50.md`, gap 2). Pinned by
    /// `a_second_bare_word_is_rejected_rather_than_becoming_the_prompt`.
    #[arg(value_name = "PROMPT", num_args = 0..=1)]
    pub prompt: Vec<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

fn parse_permission_mode(value: &str) -> Result<PermissionMode, String> {
    PermissionMode::from_str(value)
}

/// Legacy's `--deep-link-last-fetch` argParser (`src/main.tsx:994-996`):
/// `const n = Number(v); return Number.isFinite(n) ? n : undefined`.
///
/// Unlike `--task-budget` (which is policy-guarded and not declared here — see the
/// note above `--agent` in `Options`) this NEVER throws: a non-finite value
/// silently becomes `undefined`, i.e. "the trampoline did not tell us". `f64::NAN`
/// is the encoding of that outcome here, so `Some(x)` with `x.is_nan()` means
/// "flag present, no usable epoch" and a consumer must test exactly that.
/// Measured: `--deep-link-last-fetch abc` parses and boots, `... 12.5` parses and
/// boots, `... -123` parses (a legitimate pre-epoch mtime), and only a MISSING
/// value is an error (`option '--deep-link-last-fetch <ms>' argument missing`).
fn parse_deep_link_last_fetch(value: &str) -> Result<f64, String> {
    let millis = js_number_from_string(value);
    Ok(if millis.is_finite() { millis } else { f64::NAN })
}

/// Legacy's `--teammate-mode` `.choices(['auto','tmux','in-process'])`
/// (`src/main.tsx:3863`), at the per-occurrence seam for the same D1 reason
/// `parse_thinking_mode` documents: an overridden bad value must still fail.
fn parse_teammate_mode(value: &str) -> Result<String, String> {
    if matches!(value, "auto" | "tmux" | "in-process") {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "Allowed choices are auto, tmux, in-process (got {value})"
        ))
    }
}

/// Legacy's `--max-budget-usd` argParser (`src/main.tsx:982-987`), verbatim in
/// its two halves: `Number(value)`, then
/// `if (isNaN(amount) || amount <= 0) throw new Error('--max-budget-usd must be
/// a positive number greater than 0')`.
///
/// The accepted set is NOT "things `f64::from_str` parses" — `Number()` is a
/// different grammar, and every case below was measured through legacy's own
/// declaration under bun (`.lane/probe/legacy-budget-parse.out`, coercion table):
///
/// | argv value | `Number()` | legacy result |
/// |------------|-----------|---------------|
/// | `0.05`, `5`, `5.`, `05`, `1e-9` | finite > 0 | accepted |
/// | `" 5 "` (whitespace) | 5 | accepted |
/// | `0x10` | 16 | **accepted** (hex is a NativeProperty string) |
/// | `Infinity` | +∞ | accepted (`∞ > 0`) |
/// | `0`, `-0`, `-1`, `" "` (→ +0) | not > 0 | rejected |
/// | `abc`, `NaN`, `1_000`, `1,000`, `infinity` | NaN | rejected |
/// | empty string | +0 | rejected |
///
/// `-0 <= 0` is TRUE in JS, so `-0` is rejected — Rust's `f64` comparison agrees.
/// `infinity`/`NaN`/`nan` are NaN under `Number()` (the spec's StringNumericLiteral
/// names the global `Infinity` exactly), even though `f64::from_str` accepts
/// `"inf"`, `"infinity"` and `"NaN"` as finite/infinite floats. Those three are the
/// cases where naively calling `.parse::<f64>()` would have ACCEPTED what legacy
/// rejects, which is the divergence this helper exists to prevent.
///
/// The message is legacy's own clause inside clap's envelope, matching what
/// `parse_effort_value` documents for `--effort`: same rc (1), same flag, same
/// value, same text, clap's word order.
fn parse_max_budget_usd(value: &str) -> Result<f64, String> {
    let amount = js_number_from_string(value);
    if amount.is_nan() || amount <= 0.0 {
        Err("--max-budget-usd must be a positive number greater than 0".to_owned())
    } else {
        Ok(amount)
    }
}

/// `--task-budget`'s argParser (`src/main.tsx:989-993`):
/// `Number(value)` then `isNaN || <= 0 || !Number.isInteger` → the flag's own
/// clause. `Number.isInteger(1e3)` and `Number.isInteger(0x10)` are both true,
/// so the two literal forms are accepted exactly as legacy accepts them.
fn parse_task_budget(value: &str) -> Result<u64, String> {
    let tokens = js_number_from_string(value);
    if tokens.is_nan() || tokens <= 0.0 || tokens.fract() != 0.0 || !tokens.is_finite() {
        Err("--task-budget must be a positive integer".to_owned())
    } else {
        Ok(tokens as u64)
    }
}

/// ECMAScript `Number(string)` (`CanonicalNumericStringString`), scoped to what a
/// CLI argv token can be: trim WhiteSpace, empty → +0, the identifier `Infinity`
/// with an optional sign → ±∞, `0x`/`0X` hex → an integer, otherwise a decimal or
/// numeric literal (`1e-9`, `.5`, `5.`), otherwise NaN.
///
/// Deliberately NOT `str::parse::<f64>()`: that would accept `inf`, `infinity` and
/// `NaN` (all NaN or Infinity-shaped to `Number()`) and reject nothing the right
/// way for hex. The digit-by-digit scan below is also what makes `1_000` and
/// `1,000` NaN rather than 1000 — separators are not part of either grammar, and
/// `f64::from_str` rejects them too, so the two agree by exclusion here.
fn js_number_from_string(value: &str) -> f64 {
    let trimmed = value.trim_matches(|c: char| {
        // WhiteSpace + LineTerminator as the spec defines them; the ASCII subset
        // is all an argv token can realistically carry.
        c == ' '
            || (c as u32) == 0x09
            || (c as u32) == 0x0a
            || (c as u32) == 0x0b
            || (c as u32) == 0x0c
            || (c as u32) == 0x0d
            || c == '\u{a0}'
            || c == '\u{feff}'
    });
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, unsigned) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if unsigned == "Infinity" {
        return sign * f64::INFINITY;
    }
    if unsigned.starts_with("0x") || unsigned.starts_with("0X") {
        let digits = &unsigned[2..];
        if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return f64::NAN;
        }
        let mut accumulator: f64 = 0.0;
        for digit in digits.chars() {
            accumulator = accumulator * 16.0 + digit.to_digit(16).unwrap_or(0) as f64;
        }
        return sign * accumulator;
    }
    if !trimmed.chars().all(|c| {
        matches!(c, '+' | '-' | '.' | 'e' | 'E' | 'x' | 'X') || {
            let is_digit = c.is_ascii_digit();
            // `0x` inside the magnitude is handled above, so a hex prefix letter
            // anywhere else is NaN.
            is_digit
        }
    }) {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// Validate each occurrence before clap applies last-wins to repeated flags.
fn parse_effort_value(value: &str) -> Result<String, String> {
    cli_effort_level(value)
        .map(str::to_owned)
        .ok_or_else(|| format!("It must be one of: {EFFORT_CHOICES} (got {value})"))
}

/// Legacy's `--thinking` `.choices(['enabled','adaptive','disabled'])`
/// (`src/main.tsx:994`), at the per-occurrence seam for the same D1 reason
/// `parse_effort_value` gives: commander validates a `.choices` option on EVERY
/// occurrence, so `--thinking bogus --thinking enabled` is a rejection there
/// (measured: `.loop/r51-lanes/r51-thinking-oracle.txt`) even though the
/// surviving value is valid. Before `args_override_self` this CLI rejected that
/// argv as a duplicate flag — accidentally the right answer; after it, a check
/// that only reads the surviving value would have gone permissive.
///
/// No lowercasing here, unlike `--effort`: legacy has no argParser on this
/// option, so `.choices` matches exactly and `--thinking ENABLED` is invalid.
/// Measured the same way.
///
/// `validation::validate` keeps the same rule as a backstop with legacy's
/// message text (`--thinking must be enabled, adaptive, or disabled`), which is
/// now unreachable from argv. That is deliberate: `main.rs` reads this field at
/// `:4704`/`:4709` only, with no non-parser writer today, and if one is ever
/// added the backstop is what catches it. `validation::tests::
/// thinking_modes_are_validated` asserts both layers so neither can be deleted
/// as "dead" without a test going red.
/// Legacy's `--max-thinking-tokens` uses `argParser(Number)` with no
/// membership check (`src/main.tsx:982`), so this deliberately returns `Ok(NaN)`
/// for non-numeric input and accepts JS spellings such as `0x10`. Validation is
/// NOT performed here; the session resolver has to reproduce legacy's three-way
/// `> 0`, `=== 0`, otherwise branch.
fn parse_max_thinking_tokens(value: &str) -> Result<f64, String> {
    Ok(js_number_from_string(value))
}

fn parse_thinking_mode(value: &str) -> Result<String, String> {
    if matches!(value, "enabled" | "adaptive" | "disabled") {
        Ok(value.to_owned())
    } else {
        Err(format!(
            "Allowed choices are enabled, adaptive, disabled (got {value})"
        ))
    }
}

/// Split raw `--allowed-tools` / `--disallowed-tools` argv values the way
/// legacy does (`parseToolListFromCLI`, `permissionSetup.ts:813-870`).
///
/// Both `,` and ` ` separate rules, but a separator inside `(...)` is kept:
/// `Bash(git diff:*)` is one rule, and `Bash(a, b) Edit` yields
/// `["Bash(a, b)", "Edit"]`. Empty strings are skipped (legacy's
/// `if (!toolString) continue`), which is why `--allowed-tools ""` grants
/// nothing while still counting as "the flag was passed" for validation.
pub fn parse_tool_list_from_cli(tools: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for tool_string in tools {
        if tool_string.is_empty() {
            continue;
        }
        let mut current = String::new();
        let mut in_parens = false;
        for character in tool_string.chars() {
            match character {
                '(' => {
                    in_parens = true;
                    current.push(character);
                }
                ')' => {
                    in_parens = false;
                    current.push(character);
                }
                ',' | ' ' if !in_parens => {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() {
                        result.push(trimmed.to_string());
                    }
                    current.clear();
                }
                _ => current.push(character),
            }
        }
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            result.push(trimmed.to_string());
        }
    }
    result
}

#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    // Legacy renders `mcp --help` itself: commander's `mcp` command has its own
    // verb listing, which this port reproduces byte-for-byte in
    // `mcp_parent_help` (`rust/commands.rs`) and reaches via `mcp help`. Clap
    // intercepts `--help`/`-h` before any of that can run, so the user got
    // `Usage: codeness mcp [ARGS]...` -- clap's generic shape -- where the legacy
    // binary prints the nine-verb table. Disabling clap's help flag for THIS
    // variant only lets the token fall through into `GenericArgs::args`, where
    // the ported grammar already treats `--help`/`-h` as help at every position
    // (`rust/mcp.rs:10529` for the head, `:10710` anywhere in the tail, pinned
    // by the tests at `:13602`-`:13634`), so this reconnects tested code to a
    // real path rather than adding an untested one.
    //
    // Scoped to Mcp on purpose. `plugin`, `auth` and `skills` intercept --help
    // the same way, but their `help` verbs print Rust-invented usage strings,
    // not legacy's, so routing their --help there would replace one wrong shape
    // with another. Measured on the binary before deciding; those three stay a
    // separate item needing legacy's own output captured first.
    #[command(disable_help_flag = true)]
    Mcp(GenericArgs),
    // The ten verbs below (`server`, `ssh`, `open`, `auto-mode`, `up`/`rollback`,
    // `log`, `error`, `export`, `task`, `completion`) are legacy-named but NOT
    // registered by the legacy build used for parity: measured 2026-11-04,
    // `codeness-legacy <verb> --help` answers the 8491-byte TOP-LEVEL help for
    // every one of them, the same fallback a control verb (`zzz-not-a-verb`)
    // gets. Their Rust implementations are therefore the only help text that
    // can exist, and clap's `Usage: codeness.exe <verb> [ARGS]...` stub (or, for
    // `remote-control`/`remote`, the transport error) is the shape this
    // replaces. Same one-attribute trap as `Mcp`/`Auth`/`Plugin`/`Skills`: with
    // the attribute absent clap intercepts `--help`/`-h` before
    // `dispatch_command` can render the authored block. The blocks live in
    // `commands::subcommand_help_text`.
    //
    // Still on clap's stub on purpose, because their `--help` never reaches
    // `dispatch_command`: `remote-control`/`remote` are claimed
    // by the bootstrap fast path (`rust/bootstrap.rs:279-282`). Changing those
    // two files is outside this lane.
    #[command(disable_help_flag = true)]
    Server(GenericArgs),
    #[command(disable_help_flag = true)]
    Ssh(GenericArgs),
    #[command(disable_help_flag = true)]
    Open(GenericArgs),
    // Same reason as `Mcp` above, and now the second half of that note is out of
    // date for THIS variant: `auth`'s verb help no longer prints Rust-invented
    // usage strings — `rust/auth.rs` renders commander's own bytes for the parent
    // and all three verbs, pinned case by case against
    // `.loop/r53-auth-salvage/legacy-auth-probe*.txt`. Without this attribute clap
    // intercepts `--help`/`-h` before any of that runs, so `codeness auth --help`
    // answers `Usage: codeness auth [ARGS]...` where legacy prints the
    // four-verb table, and `auth badverb --help` — which legacy sends to the
    // parent help on STDOUT with rc 0 — cannot be reached at all.
    //
    // Scoped to Auth: `skills` still prints its own invented strings and is a
    // separate item.
    #[command(disable_help_flag = true)]
    Auth(GenericArgs),
    // Last two of the eleven-verb extension set (see the note above `Status`):
    // each is intercepted in `rust/main.rs` before `dispatch_command`, so the
    // flag must be disabled here to let `main.rs` route `-h`/`--help` to
    // `commands::subcommand_help_text` instead of clap's `[ARGS]...` stub.
    #[command(disable_help_flag = true)]
    Provider(GenericArgs),
    // These nine are the Rust-only verbs of the 21 clap-stub set: legacy declares
    // no top-level subcommand for any of them, which is measured rather than
    // inferred — `codeness-legacy <verb> --help` answers commander's
    // unknown-command fallback, the 8491-byte TOP-LEVEL help, for all nine and for
    // a control verb (`zzz-not-a-verb`) that exists nowhere. Captures and the
    // validation run sit in `.loop/r55c-verbs/MANIFEST.txt`.
    //
    // So there are no legacy bytes to be byte-equal to, and that is what makes the
    // flag worth disabling here rather than leaving clap to answer: for a Rust
    // extension, `--help` printing clap's `Usage: codeness.exe status [ARGS]...` is
    // not "parity-preserving", it is a stub standing where real help belongs. The
    // same reasoning and the same shape as `Skills` below — see
    // `commands::skills_command` for the precedent (`rust/commands.rs:3965-3997`).
    //
    // `provider` and `compact` are intercepted in `rust/main.rs` before dispatch,
    // so their help routing lives there and calls back into
    // `commands::subcommand_help_text`; the block beside `Context` is the last
    // of their CLI-attribute arms. They are the tenth and eleventh of the same
    // eleven (r94-cli): both now carry `disable_help_flag`, and `main.rs`
    // routes `-h`/`--help` for both before their handlers run.
    #[command(disable_help_flag = true)]
    Status(GenericArgs),
    #[command(disable_help_flag = true)]
    Context(GenericArgs),
    // Companion to `Provider` above: `compact` is intercepted in `main.rs`, so
    // clap must not claim `-h`/`--help` first.
    #[command(disable_help_flag = true)]
    Compact(GenericArgs),
    #[command(disable_help_flag = true)]
    Permissions(GenericArgs),
    #[command(disable_help_flag = true)]
    Effort(GenericArgs),
    #[command(disable_help_flag = true)]
    AddModel(GenericArgs),
    #[command(disable_help_flag = true)]
    RemoveModel(GenericArgs),
    // Salvaged plugin verb grammar owns --help/-h/help bytes (see
    // `commands::plugin_command` and `rust/plugin_grammar.rs`), so clap must not
    // intercept them here. Mirrors the Mcp variant above and the measured
    // probes in .loop/r53-lanes/plugin-verb-probes.txt; without it clap prints
    // `Usage: codeness plugin [ARGS]...` and rc 0 instead of the ported table.
    #[command(disable_help_flag = true)]
    Plugin(GenericArgs),
    #[command(name = "plugins")]
    // The alias variant needs the same treatment as `Plugin`: clap owns BOTH
    // spellings, so leaving `plugins` to intercept --help means the alias path
    // prints clap's generic usage while `plugin` prints the ported table. Measured:
    // `plugins --help` produced `Usage: codeness.exe plugins [ARGS]...`.
    #[command(disable_help_flag = true)]
    Plugins(GenericArgs),
    // These five verbs (`setup-token`, `agents`, `doctor`, `update`, `install`)
    // are the M4 item in `.loop/r55-survey/CLI-SURFACE.md`: clap intercepts
    // `--help`/`-h` before `dispatch_command` runs, so `codeness agents --help`
    // answered clap's generic `Usage: codeness.exe agents [ARGS]...` where the
    // legacy binary prints commander's own help block. Same one-attribute trap
    // `Mcp`, `Auth`, `Plugin` and `Skills` each hit; here it lets the token fall
    // through into `GenericArgs::args` so `commands::subcommand_help_text` can
    // render legacy's captured bytes (pinned in `tests/cli_fixture.rs`).
    // `update` keeps its `upgrade` alias, which carries the same treatment:
    // `#[command(disable_help_flag, alias = "upgrade")]` sets both on one variant.
    #[command(disable_help_flag = true)]
    SetupToken(GenericArgs),
    #[command(disable_help_flag = true)]
    Agents(GenericArgs),
    #[command(disable_help_flag = true)]
    AutoMode(GenericArgs),
    // `remote-control` and every alias reach the bridge host through the
    // bootstrap fast path (`rust/bootstrap.rs:279-282`), which claims
    // `remote-control|rc|remote|sync|bridge` before clap parses — so those
    // spellings already render the host's own help (`bridge_main::help_text`,
    // reached via `dispatch_remote_control`, `rust/main.rs:3229`) instead of
    // clap's stub. `assistant` is NOT in that fast-path set, so it fell to
    // clap: measured, `codeness assistant --help` printed
    // `Usage: codeness.exe remote-control [ARGS]...` (clap's stub, advertising
    // an `[ARGS]...` positional the verb does not honour) where `assistant`
    // is a legacy alias for attaching to a remote-control/bridge session. With
    // `disable_help_flag` the `--help`/`-h` token instead stays actionable:
    // `assistant --help` falls through to `assistant_command`
    // (`rust/commands.rs`), which prints the same `remote-control` usage every
    // other argv of this family gets — the honest description, not a stub.
    #[command(disable_help_flag = true, alias = "assistant")]
    RemoteControl(GenericArgs),
    // See the nine-verb note above `Status`; these are the last three of those nine.
    #[command(disable_help_flag = true)]
    Config(GenericArgs),
    #[command(disable_help_flag = true)]
    Session(GenericArgs),
    // `skills`'s help is rendered by `skills_command` (a Rust extension with no
    // legacy counterpart — see the note there), so clap must not answer
    // `--help`/`-h` first. Measured with the branch missing: `skills --help`
    // printed clap's `Usage: codeness.exe skills [ARGS]...` (97 B, rc 0) while
    // only the non-flag spelling `skills help` reached the real help text.
    #[command(disable_help_flag = true)]
    Skills(GenericArgs),
    // The ninth of the nine; see the note above `Status`.
    #[command(disable_help_flag = true)]
    Worktree(GenericArgs),
    #[command(disable_help_flag = true)]
    Doctor(GenericArgs),
    // The `upgrade` alias inherits this variant's attributes, so one
    // declaration covers both spellings; the fixture asserts `upgrade --help`
    // equals `update --help` because a clap-owned alias would otherwise print
    // clap's generic stub while `update --help` printed commander's bytes.
    #[command(disable_help_flag = true, alias = "upgrade")]
    Update(GenericArgs),
    #[command(disable_help_flag = true)]
    Install(GenericArgs),
    #[command(disable_help_flag = true, alias = "rollback")]
    Up(GenericArgs),
    #[command(disable_help_flag = true)]
    Log(GenericArgs),
    #[command(disable_help_flag = true)]
    Error(GenericArgs),
    #[command(disable_help_flag = true)]
    Export(GenericArgs),
    #[command(disable_help_flag = true)]
    Task(GenericArgs),
    #[command(disable_help_flag = true)]
    Completion(GenericArgs),
    // Defense-in-depth beside the bootstrap fast path (`rust/bootstrap.rs:279-282`,
    // `main.rs::dispatch_remote_control`, which renders `bridge_main::help_text`
    // for `remote|sync|bridge --help` today): like every other `GenericArgs` verb
    // this variant suppresses clap's `-h`/`--help` so clap never answers it with
    // its own `Usage: codeness remote [ARGS]...` stub, and so `--help` stays in
    // `GenericArgs::args` for `commands::subcommand_help_text` to route to
    // `REMOTE_HELP` (see `rust/commands.rs`). Without the attribute clap would
    // print the stub at rc 0 for any invocation that bypasses that fast path.
    #[command(
        name = "remote",
        alias = "sync",
        alias = "bridge",
        disable_help_flag = true
    )]
    Remote(GenericArgs),
}

#[derive(Clone, Debug, Args)]
pub struct GenericArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

impl Options {
    /// [`clap::Parser::try_parse_from`] with commander's required-value
    /// rewrite applied first.
    ///
    /// This is an INHERENT method so it shadows the derive's trait method at
    /// every `Options::try_parse_from(...)` call site (Rust resolves inherent
    /// methods before trait methods). That matters because the binary does not
    /// only parse through [`parse_with_explicit`]: `commands.rs`'s
    /// `effective_policy_options` re-reads the raw command line with the derive
    /// call, and the unit tests use it throughout. Routing all of them through
    /// the same rewrite keeps a swallowed value — `--agent --version` — parsed
    /// identically no matter which entry point sees the argv.
    ///
    /// Only the SPELLING of a swallowed token changes; accept/reject decisions,
    /// diagnostics, and every other token stay clap's own.
    pub fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        use clap::CommandFactory;

        let argv: Vec<String> = itr
            .into_iter()
            .map(|token| token.into().to_string_lossy().into_owned())
            .collect();
        let rewritten = rewrite_required_option_values(&Options::command(), &argv);
        <Self as clap::Parser>::try_parse_from(rewritten)
    }

    pub fn prompt_text(&self) -> String {
        self.prompt.join(" ")
    }

    /// Rules actually granted by `--allowed-tools`, split like legacy's
    /// `parseToolListFromCLI` (`permissionSetup.ts:895`). This is a GRANT
    /// list only: an absent tool is never denied by it (`:982`
    /// `alwaysAllowRules`).
    pub fn allowed_tool_rules(&self) -> Vec<String> {
        parse_tool_list_from_cli(&self.allowed_tools)
    }

    /// Rules denied by `--disallowed-tools`, split the same way
    /// (`permissionSetup.ts:898,983`).
    pub fn disallowed_tool_rules(&self) -> Vec<String> {
        parse_tool_list_from_cli(&self.disallowed_tools)
    }

    /// Whether debug logging is on, exactly legacy's `isDebugMode()`
    /// (`src/utils/debug.ts:44-57`): `--debug`/`-d` present (any filter,
    /// including bare `Some("")`), OR `--debug-to-stderr`, OR
    /// `--debug-file` present (its path implicitly enables debug).
    ///
    /// AUDIT FINDING (parsed-but-unconsumed): `main.rs` never read
    /// `debug`, `debug_to_stderr` or `debug_file` for the main session —
    /// only the unrelated bridge `parsed` struct (`main.rs:3092-3100`)
    /// carries its own `verbose`/`debug_file`. So `-p hi --debug` parsed
    /// cleanly and then did nothing: no debug log, no stderr diversion.
    /// This helper is the pure-logic half of the fix; `main.rs` still
    /// needs a one-line call to gate its logger (see wiring list in the
    /// lane handoff). `--mcp-debug` is deliberately NOT included: no
    /// consumer of `options.mcpDebug` was traced in `src/` beyond its
    /// declaration, so it must not silently turn debug logging on.
    pub fn debug_enabled(&self) -> bool {
        self.debug.is_some() || self.debug_to_stderr || self.debug_file.is_some()
    }

    /// Legacy's debug category filter, with its spelling caveat.
    ///
    /// `getDebugFilter` (`src/utils/debug.ts:73-83`) recognises ONLY the
    /// `--debug=<filter>` spelling; a space-form `--debug api` yields
    /// `null` there even though commander's parser consumed `api` as the
    /// value (and then discarded it). Clap's `debug` field cannot tell
    /// the two spellings apart once parsed, so this accessor returns the
    /// stored value verbatim and a consumer that needs legacy's exact
    /// filter semantics must re-scan raw argv for `--debug=` — recorded
    /// as a known divergence rather than papered over here. `Some("")`
    /// (bare `--debug`) means "on, no filter".
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn debug_filter(&self) -> Option<&str> {
        self.debug.as_deref()
    }

    /// `options.verbose ?? getGlobalConfig().verbose`
    /// (`src/main.tsx:1133`, and `:2936` for the interactive
    /// `AppState.verbose` transcript toggle), folded the way our
    /// valueless `bool` allows: the flag is `false` when absent, so
    /// `verbose || config_verbose` reproduces the `??` for every argv —
    /// present forces `true`, absent defers to config.
    ///
    /// AUDIT FINDING (parsed-but-only-half-consumed): the only reader
    /// of `Options::verbose` in the tree was `validation::validate`'s
    /// stream-json gate (`rust/validation.rs:173`). Every other legacy
    /// effect — `--output-format json` emitting the full message array
    /// instead of only the final result (`src/cli/print.ts:922-927`),
    /// and the interactive transcript toggle — was dropped on the
    /// floor. `main.rs` should thread `effective_verbose(config.verbose)`
    /// into its print/output path instead of ignoring the field.
    pub fn effective_verbose(&self, config_verbose: bool) -> bool {
        self.verbose || config_verbose
    }

    /// `Boolean(options.sdkUrl)` (`src/cli/print.ts:774`, `src/main.tsx:1242`):
    /// the empty string is falsy, so `--sdk-url ''` takes the non-SDK path
    /// everywhere.
    pub fn sdk_url_enabled(&self) -> bool {
        self.sdk_url.as_deref().is_some_and(|url| !url.is_empty())
    }

    /// The `if (sdkUrl)` promotion block (`src/main.tsx:1242-1257`), applied in
    /// place before `validation::validate`:
    ///
    /// * `if (!inputFormat) inputFormat = 'stream-json'` — only when the flag
    ///   is absent. An explicit `--input-format text` stays `text`, so
    ///   `src/main.tsx:1836` refuses it instead of this promotion hiding the
    ///   conflict.
    /// * `if (!outputFormat) outputFormat = 'stream-json'`, same rule.
    /// * `if (options.verbose === undefined) verbose = true` combined with the
    ///   fold at `:1133` (`options.verbose ?? config.verbose`). This port has
    ///   no `--no-verbose` and no way to spell "explicitly false", so every
    ///   reachable arm ends true: absent flag + config false is promoted to
    ///   true, absent flag + config true is already true, and a present
    ///   `--verbose` is true.
    /// * `if (!options.print) print = true` — `--print` is set even when the
    ///   user did not pass `-p`.
    pub fn apply_sdk_url_defaults(&mut self, explicit: ExplicitFlags) {
        if !self.sdk_url_enabled() {
            return;
        }
        if !explicit.input_format {
            self.input_format = InputFormat::StreamJson;
        }
        if !explicit.output_format {
            self.output_format = OutputFormat::StreamJson;
        }
        self.verbose = true;
        self.print = true;
    }

    /// Rescue the prompt when a variadic flag swallowed it.
    ///
    /// `--mcp-config`, `--tools`, `--allowed-tools`, `--disallowed-tools`,
    /// `--add-dir`, `--file`, `--betas` are all `<...>` variadic (`src/main.tsx:994`),
    /// so a bare word after one is consumed by the flag, not the `[prompt]`
    /// positional — commander behaves the same way (measured: `-p
    /// --mcp-config cfg.json hello` yields `mcpConfig: ["cfg.json","hello"]`
    /// and no prompt). Legacy callers therefore put the prompt FIRST
    /// (`-p hello --mcp-config cfg.json`). This CLI's fixtures instead call
    /// `-p --mcp-config <cfg> hello` (test `migration_wave2.rs:820,842`) and
    /// need `hello` promoted to the prompt: `--mcp-config` takes files or
    /// inline JSON, so a trailing bare word that is neither a readable config
    /// path nor a truthy JSON document cannot be a config and must be the
    /// prompt (exactly one: legacy's `[prompt]` arity guarantees at most one).
    /// Only runs when `prompt` is empty, so a caller who already supplied the
    /// prompt keeps the exact commander split.
    pub fn rescue_swallowed_prompt(&mut self) {
        if !self.prompt.is_empty() {
            return;
        }
        let trailing = self.mcp_config.last().cloned();
        if let Some(word) = trailing {
            if self.mcp_config.len() < 2 {
                return;
            }
            // A word that reads as a config is kept as one; only a word that
            // is neither JSON nor an on-disk file is rescued. This keeps
            // `-p --mcp-config a.json b.json` (two configs, no prompt, stdin
            // path) intact.
            if mcp::mcp_config_item_document(&word).is_ok() {
                return;
            }
            self.mcp_config.pop();
            self.prompt.push(word);
        }
    }
}

/// `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` — legacy's opt-in for auto-resuming an
/// interrupted turn (`src/cli/print.ts:1169-1192`).
///
/// The truthiness reader (`isEnvTruthy`, `src/utils/envUtils.ts:32-37`) already
/// lives in [`config`] as [`config::is_env_truthy`] / [`config::env_truthy`],
/// so the gate itself is here: it is a CLI-behaviour switch the resume call
/// sites resolve once, not a settings value.
pub const RESUME_INTERRUPTED_TURN_ENV: &str = "CLAUDE_CODE_RESUME_INTERRUPTED_TURN";

/// Resolved `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` gate, from a raw value.
///
/// Legacy's anchor (`src/cli/print.ts:1169-1192`) is:
///
/// ```text
/// const resumeInterruptedTurnEnv = process.env.CLAUDE_CODE_RESUME_INTERRUPTED_TURN
/// if (turnInterruptionState && turnInterruptionState.kind !== 'none' && resumeInterruptedTurnEnv) {
///   removeInterruptedMessage(mutableMessages, turnInterruptionState.message)
///   enqueue({ mode: 'prompt', value: turnInterruptionState.message.message.content, ... })
/// }
/// ```
///
/// So the flag only moves the DECISION (re-offer the prompt) to the caller; it
/// never rewrites the prompt. The accepted values are the `isEnvTruthy` table
/// (`src/utils/envUtils.ts:32-37`: `['1','true','yes','on']` after
/// `toLowerCase().trim()`), and every other value — including the
/// `isEnvDefinedFalsy` spellings `0/false/no/off` — resolves to OFF, i.e. "not
/// set": resume plainly and the interrupted prompt stays in the transcript
/// exactly as it does today.
///
/// Deliberate deviation, recorded per the restoration notes: legacy's `if
/// (... && resumeInterruptedTurnEnv)` is plain JS string truthiness, so a LEGACY
/// run treats `CLAUDE_CODE_RESUME_INTERRUPTED_TURN=0` (or `=banana`) as ON.
/// This port uses the `isEnvTruthy` allowlist instead, matching every other
/// `CLAUDE_CODE_*` gate in this tree (`config.rs:3857`, `config.rs:8264`), so an
/// operator who writes `=0` gets the off state they asked for rather than a
/// surprise re-enqueue.
pub fn resume_interrupted_turn_from(raw: Option<&str>) -> bool {
    raw.is_some_and(config::is_env_truthy)
}

/// [`resume_interrupted_turn_from`] against the process environment.
///
/// A non-UTF-8 value reads as unset (`std::env::var` errors with `NotUnicode`);
/// legacy cannot see one at all — `process.env` only carries JS strings — so
/// "unset" is the faithful answer rather than inventing ON.
pub fn resume_interrupted_turn_enabled() -> bool {
    resume_interrupted_turn_from(std::env::var(RESUME_INTERRUPTED_TURN_ENV).ok().as_deref())
}

/// `CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES` — legacy's env half of the
/// `--include-partial-messages` gate (`src/main.tsx:1231-1232`, the only reader
/// of this variable in `src/`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INCLUDE_PARTIAL_MESSAGES_ENV: &str = "CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES";

/// Resolved `effectiveIncludePartialMessages`, from the flag and a raw value.
///
/// Legacy's anchor (`src/main.tsx:1231-1232`):
///
/// ```text
/// // Allow env var to enable partial messages (used by sandbox gateway for baku)
/// const effectiveIncludePartialMessages = includePartialMessages || isEnvTruthy(process.env.CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES);
/// ```
///
/// The env half is exactly the `isEnvTruthy` table (`src/utils/envUtils.ts:32-37`):
///
/// ```text
/// export function isEnvTruthy(envVar: string | boolean | undefined): boolean {
///   if (!envVar) return false
///   if (typeof envVar === 'boolean') return envVar
///   const normalizedValue = envVar.toLowerCase().trim()
///   return ['1', 'true', 'yes', 'on'].includes(normalizedValue)
/// }
/// ```
///
/// so unset, `""`, `"0"`, `"false"` and `"banana"` are OFF, while `"1"`,
/// `"true"`, `"yes"` and `"on"` — any case, surrounding blanks allowed — are
/// ON. This gate carries NO divergence, unlike [`resume_interrupted_turn_from`]:
/// legacy already reads the variable through `isEnvTruthy` itself, and the flag
/// can only force the result ON (`||`, not a switch).
///
/// The flag is a parameter as well as the raw env value because the resolved
/// value IS the `Options::include_partial_messages` field, and legacy judges the
/// EFFECTIVE value in its own validation (`src/main.tsx:1853-1859` reads
/// `effectiveIncludePartialMessages`): an env-only enable is held to `--print`
/// plus `--output-format=stream-json` exactly as a flag enable is. The `main.rs`
/// patch folding this in therefore sits before `validation::validate`.
///
/// A non-UTF-8 value reads as unset, exactly like
/// [`resume_interrupted_turn_enabled`]: `process.env` cannot carry one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_include_partial_messages_from(
    include_partial_messages: bool,
    raw: Option<&str>,
) -> bool {
    include_partial_messages || raw.is_some_and(config::is_env_truthy)
}

/// [`effective_include_partial_messages_from`] against the process environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn effective_include_partial_messages(include_partial_messages: bool) -> bool {
    effective_include_partial_messages_from(
        include_partial_messages,
        std::env::var(INCLUDE_PARTIAL_MESSAGES_ENV).ok().as_deref(),
    )
}

/// `CLAUDE_CODE_REMOTE` — legacy's CCR/remote-session marker, and the env half
/// of the all-hook-events gate (`src/main.tsx:1234-1239`).
pub const REMOTE_ENV: &str = "CLAUDE_CODE_REMOTE";

/// Resolved `setAllHookEventsEnabled(true)` decision, from the flag and a raw
/// value.
///
/// Legacy's anchor (`src/main.tsx:1234-1239`):
///
/// ```text
/// // Enable all hook event types when explicitly requested via SDK option
/// // or when running in CLAUDE_CODE_REMOTE mode (CCR needs them).
/// // Without this, only SessionStart and Setup events are emitted.
/// if (includeHookEvents || isEnvTruthy(process.env.CLAUDE_CODE_REMOTE)) {
///   setAllHookEventsEnabled(true);
/// }
/// ```
///
/// The env half is the same `isEnvTruthy` table quoted on
/// [`effective_include_partial_messages_from`] (`src/utils/envUtils.ts:32-37`),
/// so `"0"`, `""` and junk leave only the always-on `SessionStart`/`Setup`
/// events visible — what a non-remote session must see. No divergence on this
/// half either: legacy already routes it through `isEnvTruthy`, and every other
/// `CLAUDE_CODE_REMOTE` reader in this tree uses the same table
/// (`main.rs:1564`, `:3602`, `:3709`, `:10699` via `config::env_truthy`).
///
/// The port has TWO renderers of this one decision, which is why the gate is
/// resolved into `Options` and read from both instead of being patched at a
/// single call site:
///
/// - the registry's `emit_hooks` field (`main.rs:9169`, gating the
///   `hook_started`/`hook_response` frames at `main.rs:13415` and the progress
///   sink at `main.rs:13477`), fed from `options.include_hook_events` at
///   `main.rs:10804`;
/// - the stream writer's `include_hooks` (`output.rs:788`, fed at
///   `output.rs:1181`, gating non-always-on hook events at `output.rs:1913` —
///   the same split as `hooks::HookEventBroadcaster::should_emit`,
///   `hooks.rs:4697-4700`).
///
/// `hooks::HookEventBroadcaster::set_all_hook_events_enabled`
/// (`hooks.rs:4692`) is the legacy-mirroring twin of this decision but has no
/// production caller, so it is not the wiring point.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn all_hook_events_from(include_hook_events: bool, raw: Option<&str>) -> bool {
    include_hook_events || raw.is_some_and(config::is_env_truthy)
}

/// [`all_hook_events_from`] against the process environment.
///
/// A non-UTF-8 value reads as unset, exactly like
/// [`resume_interrupted_turn_enabled`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn all_hook_events_requested(include_hook_events: bool) -> bool {
    all_hook_events_from(
        include_hook_events,
        std::env::var(REMOTE_ENV).ok().as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The commander diagnostic shape has no blank line, usage block, or help trailer.
    /// Effort appends the two Rust-specific levels to the legacy choices.
    #[test]
    fn legacy_option_value_diagnostics_are_byte_exact() {
        let cases = [
            (
                &["codeness", "--agent"][..],
                "error: option '--agent <agent>' argument missing\n",
            ),
            (
                &["codeness", "--verbose=bogus"][..],
                "error: unknown option '--verbose=bogus'\n",
            ),
            (
                &["codeness", "--effort", "bogus"][..],
                "error: option '--effort <level>' argument 'bogus' is invalid. It must be one of: low, medium, high, max, xhigh, none, auto\n",
            ),
            (
                &["codeness", "--input-format", "bogus"][..],
                "error: option '--input-format <format>' argument 'bogus' is invalid. Allowed choices are text, stream-json.\n",
            ),
            (
                &["codeness", "--teammate-mode", "bogus"][..],
                "error: option '--teammate-mode <mode>' argument 'bogus' is invalid. Allowed choices are auto, tmux, in-process.\n",
            ),
            (
                &["codeness", "--thinking", "bogus"][..],
                "error: option '--thinking <mode>' argument 'bogus' is invalid. Allowed choices are enabled, adaptive, disabled.\n",
            ),
        ];
        for (args, expected) in cases {
            let argv = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let error = parse_with_explicit(&argv).expect_err("invalid argv must be rejected");
            assert_eq!(
                error.to_string().as_bytes(),
                expected.as_bytes(),
                "argv={args:?}"
            );
        }
    }

    #[test]
    fn legacy_attached_value_and_missing_alias_diagnostics_are_byte_exact() {
        let cases = [
            (
                &["codeness", "--effort=bogus"][..],
                "error: option '--effort <level>' argument 'bogus' is invalid. It must be one of: low, medium, high, max, xhigh, none, auto\n",
            ),
            (
                &["codeness", "--input-format=bogus"][..],
                "error: option '--input-format <format>' argument 'bogus' is invalid. Allowed choices are text, stream-json.\n",
            ),
            (
                &["codeness", "--teammate-mode=bogus"][..],
                "error: option '--teammate-mode <mode>' argument 'bogus' is invalid. Allowed choices are auto, tmux, in-process.\n",
            ),
            (
                &["codeness", "--thinking=bogus"][..],
                "error: option '--thinking <mode>' argument 'bogus' is invalid. Allowed choices are enabled, adaptive, disabled.\n",
            ),
            (
                &["codeness", "-n"][..],
                "error: option '-n, --name <name>' argument missing\n",
            ),
        ];
        for (args, expected) in cases {
            let argv = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            let error = parse_with_explicit(&argv).expect_err("invalid argv must be rejected");
            assert_eq!(
                error.to_string().as_bytes(),
                expected.as_bytes(),
                "argv={args:?}"
            );
        }
    }

    #[test]
    fn choice_errors_keep_their_bytes_around_help_and_version() {
        let expected = "error: option '--input-format <format>' argument 'bogus' is invalid. Allowed choices are text, stream-json.\n";
        for args in [
            &["codeness", "--help", "--input-format", "bogus"][..],
            &["codeness", "--input-format", "bogus", "--version"][..],
        ] {
            let argv = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            assert_eq!(help_request_prefix(&argv), None, "argv={args:?}");
            let error = parse_with_explicit(&argv).expect_err("invalid choice must win");
            assert_eq!(
                error.to_string().as_bytes(),
                expected.as_bytes(),
                "argv={args:?}"
            );
        }
    }

    #[test]
    fn parses_short_session_aliases_and_legacy_permission_values() {
        let options = Options::try_parse_from([
            "codeness",
            "-c",
            "-r",
            "--permission-mode",
            "acceptEdits",
            "-p",
            "hello",
        ])
        .unwrap();
        assert!(options.continue_session);
        assert_eq!(options.resume, Some(String::new()));
        assert_eq!(options.permission_mode, Some(PermissionMode::AcceptEdits));
    }

    /// Legacy declares `[prompt]` as a single argument and commander enforces
    /// it: `codeness hello there` exits 1 with
    /// `error: too many arguments. Expected 1 argument but got 2.`, and
    /// `-p hello there` is rejected the same way. Measured against the real
    /// legacy CLI on 2026-10-18 and re-measured 2026-10-23, when it was found
    /// that the `num_args = 1` this file used to declare did NOT enforce it --
    /// on a `Vec` positional clap applies `num_args` per occurrence, so two
    /// bare words became two elements and the TUI booted. A quoted multi-word
    /// prompt must still pass, because that is how every `tests/` fixture and
    /// every real caller sends one.
    #[test]
    fn a_second_bare_word_is_rejected_rather_than_becoming_the_prompt() {
        let two_words = Options::try_parse_from(["codeness", "hello", "there"]);
        assert!(
            two_words.is_err(),
            "legacy exits 1 on two bare words; clap accepted {:?} instead",
            two_words.map(|options| options.prompt)
        );
        assert!(
            Options::try_parse_from(["codeness", "-p", "hello", "there"]).is_err(),
            "the same arity applies after --print"
        );
        // The half that must keep working: one element, whatever it contains.
        let quoted = Options::try_parse_from(["codeness", "hello there, friend"])
            .expect("a quoted multi-word prompt is one argv element");
        assert_eq!(quoted.prompt, vec!["hello there, friend".to_owned()]);
        assert_eq!(quoted.prompt_text(), "hello there, friend");
        assert!(
            Options::try_parse_from(["codeness"]).is_ok(),
            "zero prompts stays parseable: the TUI and the piped-stdin paths"
        );
    }

    #[test]
    fn parses_variadic_lists_and_camel_case_aliases() {
        let options = Options::try_parse_from([
            "codeness",
            "--allowedTools",
            "Read,Edit",
            "--add-dir",
            "one",
            "two",
            "-p",
            "hello",
        ])
        .unwrap();
        // The raw argv value stays whole, exactly as commander hands it to
        // legacy; comma splitting happens in the legacy character walker.
        assert_eq!(options.allowed_tools, ["Read,Edit"]);
        assert_eq!(options.allowed_tool_rules(), ["Read", "Edit"]);
        assert_eq!(
            options.add_dir,
            [PathBuf::from("one"), PathBuf::from("two")]
        );
    }

    #[test]
    fn allowed_and_disallowed_tools_are_variadic_and_accumulate() {
        // Measured on commander 13.1.0: a variadic option consumes every
        // following bare word and repeated occurrences accumulate.
        let options = Options::try_parse_from([
            "codeness",
            "--allowedTools",
            "Bash",
            "Edit",
            "--allowed-tools",
            "Read",
            "-p",
            "hello",
        ])
        .unwrap();
        assert_eq!(options.allowed_tools, ["Bash", "Edit", "Read"]);
        assert_eq!(options.prompt_text(), "hello");

        let denied = Options::try_parse_from([
            "codeness",
            "--disallowedTools",
            "Write",
            "Bash(rm:*)",
            "--disallowed-tools",
            "WebFetch",
            "-p",
            "hello",
        ])
        .unwrap();
        assert_eq!(denied.disallowed_tools, ["Write", "Bash(rm:*)", "WebFetch"]);
        assert_eq!(denied.prompt_text(), "hello");
    }

    /// The shape every CLI fixture uses after the variadic change: the prompt
    /// is the FIRST bare argument and the tool flags follow it. This pins the
    /// split so a permission regression cannot hide behind argv parsing.
    #[test]
    fn prompt_before_variadic_tool_flags_stays_the_prompt() {
        let options = Options::try_parse_from([
            "codeness",
            "-p",
            "read",
            "--tools",
            "Read",
            "--allowed-tools",
            "Read",
            "--disallowed-tools",
            "Read",
        ])
        .unwrap();
        assert_eq!(options.prompt_text(), "read");
        assert_eq!(options.tools, ["Read"]);
        assert_eq!(options.allowed_tool_rules(), ["Read"]);
        assert_eq!(options.disallowed_tool_rules(), ["Read"]);
        assert!(options.print);
    }

    #[test]
    fn allowed_tools_variadic_stops_at_the_next_option() {
        let stopped =
            Options::try_parse_from(["codeness", "--allowed-tools", "Read", "-p", "hello"])
                .unwrap();
        assert_eq!(stopped.allowed_tools, ["Read"]);
        assert_eq!(stopped.prompt_text(), "hello");

        // Like legacy, a bare word after the flag is a tool, not the prompt.
        let consumed =
            Options::try_parse_from(["codeness", "--allowed-tools", "Read", "hello"]).unwrap();
        assert_eq!(consumed.allowed_tools, ["Read", "hello"]);
        assert!(consumed.prompt.is_empty());
    }

    #[test]
    fn tool_rule_split_matches_the_legacy_walker() {
        // `permissionSetup.ts:813-870`: comma AND space separate outside
        // parens; separators inside `(...)` are kept.
        assert_eq!(parse_tool_list_from_cli(&[]), Vec::<String>::new());
        assert_eq!(
            parse_tool_list_from_cli(&[String::new()]),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_tool_list_from_cli(&["Read,Edit Bash".to_string()]),
            ["Read", "Edit", "Bash"]
        );
        assert_eq!(
            parse_tool_list_from_cli(&["Bash(a, b) Edit".to_string()]),
            ["Bash(a, b)", "Edit"]
        );
        assert_eq!(
            parse_tool_list_from_cli(&["Bash(gh pr view:*)".to_string()]),
            ["Bash(gh pr view:*)"]
        );
        assert_eq!(
            parse_tool_list_from_cli(&["  Read  ".to_string()]),
            ["Read"]
        );
        assert_eq!(
            parse_tool_list_from_cli(&["Read,Edit".to_string(), "Bash(git:*) Glob".to_string()]),
            ["Read", "Edit", "Bash(git:*)", "Glob"]
        );
    }

    #[test]
    fn allowed_tools_help_matches_legacy_wording() {
        use clap::CommandFactory;
        let help = Options::command().term_width(200).render_help().to_string();
        // Clap's rendering of the variadic + visible alias: the legacy flag is
        // `<tools...>` and lists both spellings; clap upper-cases the value
        // name and appends the alias note. The behaviour and wording match.
        assert!(help.contains("--allowed-tools <TOOLS>..."), "help={help}");
        assert!(help.contains("[alias: --allowedTools]"), "help={help}");
        assert!(
            help.contains("--disallowed-tools <TOOLS>..."),
            "help={help}"
        );
        assert!(help.contains("[alias: --disallowedTools]"), "help={help}");
        assert!(help.contains(
            "Comma or space-separated list of tool names to allow (e.g. \"Bash(git:*) Edit\")"
        ));
        assert!(help.contains(
            "Comma or space-separated list of tool names to deny (e.g. \"Bash(git:*) Edit\")"
        ));
    }

    #[test]
    fn permission_mode_help_row_matches_legacy_and_hides_auto() {
        use clap::CommandFactory;
        let help = Options::command()
            .term_width(200)
            .render_long_help()
            .to_string();
        assert!(help.contains("--permission-mode <mode>"), "help={help}");
        assert!(
            help.contains(
                "Permission mode to use for the session (choices: \"acceptEdits\", \"bypassPermissions\", \"default\", \"dontAsk\", \"plan\")"
            ),
            "help={help}"
        );
        // Quoted choices appear only on this row, so the absence of a quoted
        // `"auto"` proves it is not advertised (the parser still accepts it).
        assert!(
            !help.contains("\"auto\""),
            "auto must stay out of the advertised help: {help}"
        );
        // `auto` stays parseable for the internal spawn path
        // (`swarm/teammate.rs` pushes it); the approval-engine gate refuses it.
        let options = Options::try_parse_from(["codeness", "--permission-mode", "auto"]).unwrap();
        assert_eq!(options.permission_mode, Some(PermissionMode::Auto));
    }

    #[test]
    fn auto_permission_is_parseable_for_explicit_validation() {
        let options = Options::try_parse_from(["codeness", "--permission-mode", "auto"]).unwrap();
        assert_eq!(options.permission_mode, Some(PermissionMode::Auto));
    }

    #[test]
    fn thinking_and_max_turns_are_parseable() {
        let options =
            Options::try_parse_from(["codeness", "--thinking", "enabled", "--max-turns", "3"])
                .unwrap();
        assert_eq!(options.thinking.as_deref(), Some("enabled"));
        assert_eq!(options.max_turns, Some(3));
    }

    #[test]
    fn max_thinking_tokens_uses_javascript_number_not_an_integer_domain() {
        let parsed = |raw: &str| {
            Options::try_parse_from(["codeness", "--max-thinking-tokens", raw, "-p", "hi"])
                .unwrap_or_else(|error| panic!("legacy Number() accepts {raw:?}: {error}"))
                .max_thinking_tokens
                .expect("the flag carries a value")
        };
        assert_eq!(parsed("2048"), 2048.0);
        assert_eq!(parsed("2e3"), 2000.0);
        assert_eq!(parsed("0x10"), 16.0);
        assert_eq!(parsed("0"), 0.0);
        assert_eq!(parsed("-1"), -1.0);
        assert!(parsed("not-a-number").is_nan());
    }

    /// The `--thinking` twin of the effort finding, from the same measurement:
    /// commander's `.choices()` validates per occurrence
    /// (`.loop/r51-lanes/r51-thinking-oracle.txt`), and unlike `--effort` the
    /// option has NO argParser, so the match is case-SENSITIVE.
    #[test]
    fn thinking_domain_is_enforced_per_occurrence_and_case_sensitively() {
        for accepted in ["enabled", "adaptive", "disabled"] {
            let options = Options::try_parse_from(["codeness", "--thinking", accepted, "-p", "hi"])
                .unwrap_or_else(|error| panic!("--thinking {accepted} must parse: {error}"));
            assert_eq!(options.thinking.as_deref(), Some(accepted));
        }
        for rejected in ["invalid", "ENABLED", "Enabled", "", "auto"] {
            assert!(
                Options::try_parse_from(["codeness", "--thinking", rejected, "-p", "hi"]).is_err(),
                "legacy's .choices rejects {rejected:?}"
            );
        }
        // The D1 interaction: a bad occurrence that loses the last-wins race is
        // still refused, because the check runs per occurrence.
        for argv in [
            [
                "codeness",
                "--thinking",
                "bogus",
                "--thinking",
                "enabled",
                "-p",
                "hi",
            ],
            [
                "codeness",
                "--thinking",
                "enabled",
                "--thinking",
                "bogus",
                "-p",
                "hi",
            ],
        ] {
            assert!(
                Options::try_parse_from(argv).is_err(),
                "an overridden bad --thinking must still be refused: {argv:?}"
            );
        }
        let repeated = Options::try_parse_from([
            "codeness",
            "--thinking",
            "adaptive",
            "--thinking",
            "disabled",
            "-p",
            "hi",
        ])
        .expect("two valid --thinking occurrences are last-wins");
        assert_eq!(repeated.thinking.as_deref(), Some("disabled"));
    }

    #[test]
    fn skills_subcommand_accepts_only_trailing_arguments_for_validation() {
        let options = Options::try_parse_from(["codeness", "skills"]).unwrap();
        assert!(matches!(options.command, Some(Command::Skills(args)) if args.args.is_empty()));
    }

    #[test]
    fn remote_without_description_does_not_consume_following_option() {
        let options = Options::try_parse_from(["codeness", "--remote", "-p", "hello"]).unwrap();
        assert_eq!(options.remote, Some(String::new()));
        assert!(options.print);
    }

    #[test]
    fn plugin_dir_repetition_does_not_swallow_following_prompt_or_option() {
        let options = Options::try_parse_from([
            "codeness",
            "--plugin-dir",
            "one",
            "--plugin-dir",
            "two",
            "-p",
            "hello",
        ])
        .unwrap();
        assert_eq!(
            options.plugin_dir,
            [PathBuf::from("one"), PathBuf::from("two")]
        );
        assert_eq!(options.prompt_text(), "hello");
    }

    #[test]
    fn worktree_and_tmux_are_parseable_for_explicit_unavailable_errors() {
        let options =
            Options::try_parse_from(["codeness", "--worktree", "topic", "--tmux"]).unwrap();
        assert_eq!(options.worktree.as_deref(), Some("topic"));
        assert!(options.tmux);
    }

    #[test]
    fn a_valued_tmux_is_named_as_the_unknown_option_legacy_reports() {
        // `src/main.tsx:3818` declares `--tmux` as a BOOLEAN, so commander's
        // `--name=value` arm (`command.js:1802-1808`, required/optional only)
        // never matches and the whole token is unknown — measured on the legacy
        // build as `error: unknown option '--tmux=classic'`, rc 1.
        let argv = ["codeness", "--tmux=classic"].map(String::from);
        let error = parse_with_explicit(&argv).expect_err("--tmux takes no value");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_eq!(
            error.to_string(),
            "error: unknown option '--tmux=classic'\n"
        );

        // Every boolean flag gets commander's diagnostic for the `=value`
        // spelling (`cli-GEN-3`), not only `--tmux`; `--verbose=bogus` is the
        // measured legacy line. The boolean spelling of `--tmux` still parses
        // as the flag it is.
        let verbose = ["codeness", "--verbose=1"].map(String::from);
        let reshaped = parse_with_explicit(&verbose).expect_err("--verbose takes no value");
        assert_eq!(reshaped.kind(), clap::error::ErrorKind::UnknownArgument);
        assert_eq!(
            reshaped.to_string(),
            "error: unknown option '--verbose=1'\n"
        );
        assert!(
            Options::try_parse_from(["codeness", "--tmux"])
                .unwrap()
                .tmux
        );
    }

    #[test]
    fn variadic_tools_stop_at_an_explicit_prompt_terminator() {
        let options =
            Options::try_parse_from(["codeness", "-p", "--tools", "Read", "--", "inspect"])
                .unwrap();
        assert_eq!(options.tools, ["Read"]);
        assert_eq!(options.prompt_text(), "inspect");
    }
    #[test]
    fn hooks_config_survives_resume_before_a_slash_prompt() {
        let options = Options::try_parse_from([
            "codeness",
            "-p",
            "--resume",
            "hooked",
            "--hooks-config",
            "hooks.json",
            "/compact keep it short",
        ])
        .unwrap();
        assert_eq!(options.hooks_config, Some(PathBuf::from("hooks.json")));
        assert_eq!(options.prompt_text(), "/compact keep it short");
    }
    #[test]
    fn provider_and_dump_system_prompt_are_parseable() {
        let options =
            Options::try_parse_from(["codeness", "--provider", "gemini", "-p", "hello"]).unwrap();
        assert_eq!(options.provider.as_deref(), Some("gemini"));
        assert!(!options.dump_system_prompt);

        let dump = Options::try_parse_from(["codeness", "--dump-system-prompt"]).unwrap();
        assert!(dump.dump_system_prompt);
        assert!(dump.prompt.is_empty());
    }

    #[test]
    fn strict_mcp_config_is_a_valueless_flag() {
        // Legacy coerces it with `() => true` (main.tsx:1006), so it takes no
        // value and must not swallow the following token the way a valued
        // option would.
        let options =
            Options::try_parse_from(["codeness", "--strict-mcp-config", "-p", "hello"]).unwrap();
        assert!(options.strict_mcp_config);
        assert_eq!(options.prompt_text(), "hello");

        let off = Options::try_parse_from(["codeness", "-p", "hello"]).unwrap();
        assert!(!off.strict_mcp_config);
    }

    #[test]
    fn verbose_is_a_valueless_flag() {
        // Legacy `--verbose` (main.tsx:982) is declared with no value
        // placeholder, so it is boolean and must not swallow the next token.
        let options = Options::try_parse_from(["codeness", "--verbose", "-p", "hello"]).unwrap();
        assert!(options.verbose);
        assert_eq!(options.prompt_text(), "hello");

        let off = Options::try_parse_from(["codeness", "-p", "hello"]).unwrap();
        assert!(!off.verbose);

        // `--verbose=level` is not a legacy spelling: the value is rejected
        // rather than silently accepted as a log level.
        assert!(Options::try_parse_from(["codeness", "--verbose=verbose"]).is_err());
    }

    #[test]
    fn debug_takes_an_optional_filter_and_never_swallows_options() {
        // Legacy `-d, --debug [filter]` (main.tsx:977): present without a value
        // still means "debug on", which `Some("")` carries.
        let bare = Options::try_parse_from(["codeness", "-d", "-p", "hello"]).unwrap();
        assert_eq!(bare.debug.as_deref(), Some(""));
        assert!(bare.print);

        let long =
            Options::try_parse_from(["codeness", "--debug", "api,hooks", "-p", "hello"]).unwrap();
        assert_eq!(long.debug.as_deref(), Some("api,hooks"));
        assert_eq!(long.prompt_text(), "hello");

        let equals =
            Options::try_parse_from(["codeness", "--debug=!1p,!file", "-p", "hello"]).unwrap();
        assert_eq!(equals.debug.as_deref(), Some("!1p,!file"));

        let off = Options::try_parse_from(["codeness", "-p", "hello"]).unwrap();
        assert!(off.debug.is_none());
    }

    #[test]
    fn debug_to_stderr_parses_and_stays_hidden() {
        // Legacy hides this one with hideHelp() (main.tsx:982), so it must
        // parse but must not appear in `--help`.
        let options =
            Options::try_parse_from(["codeness", "--debug-to-stderr", "-p", "hello"]).unwrap();
        assert!(options.debug_to_stderr);
        assert_eq!(options.prompt_text(), "hello");

        let rendered = Options::try_parse_from(["codeness", "--help"])
            .unwrap_err()
            .to_string();
        assert!(!rendered.contains("--debug-to-stderr"));
    }

    #[test]
    fn legacy_debug_and_verbose_help_wording_is_preserved() {
        use clap::CommandFactory;
        let help = Options::command().term_width(200).render_help().to_string();
        assert!(help.contains(
            "Enable debug mode with optional category filtering (e.g., \"api,hooks\" or \"!1p,!file\")"
        ));
        assert!(
            help.contains(
                "Write debug logs to a specific file path (implicitly enables debug mode)"
            )
        );
        assert!(help.contains("Override verbose mode setting from config"));
        assert!(help.contains(
            "[DEPRECATED. Use --debug instead] Enable MCP debug mode (shows MCP server errors)"
        ));
    }

    #[test]
    fn debug_file_carries_the_path() {
        // Legacy re-reads the path from raw argv (debug.ts:91-102) after its
        // parser throws the value away; carrying it here keeps the effect.
        let options =
            Options::try_parse_from(["codeness", "--debug-file", "out.txt", "-p", "hello"])
                .unwrap();
        assert_eq!(options.debug_file, Some(PathBuf::from("out.txt")));

        let equals = Options::try_parse_from(["codeness", "--debug-file=out.txt"]).unwrap();
        assert_eq!(equals.debug_file, Some(PathBuf::from("out.txt")));

        let missing = Options::try_parse_from(["codeness", "--debug-file"]);
        assert!(missing.is_err());
    }

    #[test]
    fn mcp_debug_is_parseable() {
        let options = Options::try_parse_from(["codeness", "--mcp-debug", "-p", "hello"]).unwrap();
        assert!(options.mcp_debug);
        assert!(options.debug.is_none());
        assert_eq!(options.prompt_text(), "hello");
    }

    #[test]
    fn d2e_is_not_a_spelling_clap_can_read_unaided() {
        // Raw clap reads `-d2e` as `-d` with filter `2e`, which is NOT legacy's
        // meaning: `-d` takes an optional value, so a multi-character short flag
        // is greedy here exactly as it is in commander. `src/main.tsx:588-592`
        // exists precisely to rewrite the token before the parser sees it, and
        // `bootstrap::apply_rewrites` carries that rewrite in this port (its
        // test asserts the rewritten form). This test pins the reason the
        // rewrite cannot be dropped as redundant.
        let raw = Options::try_parse_from(["codeness", "-d2e"]).unwrap();
        assert_eq!(raw.debug.as_deref(), Some("2e"));
        assert!(!raw.debug_to_stderr);
    }

    // ---------------------------------------------------------------------
    // D1 — repeated valued flags: commander last-wins, clap used to hard-fail
    // ---------------------------------------------------------------------

    /// Commander silently keeps the LAST value of a repeated non-collection
    /// option; clap's default is a hard `cannot be used multiple times` error,
    /// which this CLI used to emit for `-p -p hello` and
    /// `--model opus --model sonnet -p hi`. Both forms were measured on the real
    /// legacy binary (rc 124 = still booting, so the parse passed) and against
    /// commander 13.1.0 with legacy's own declarations
    /// (`.loop/r51-lanes/r51-legacy-parser-oracle.txt`:
    /// `["--model","opus","--model","sonnet","-p","hi"] -> ACCEPT model="sonnet"`,
    /// `["-p","-p","hello"] -> ACCEPT prompt=["hello"]`).
    #[test]
    fn a_repeated_scalar_flag_takes_the_last_value_like_commander() {
        let model = Options::try_parse_from([
            "codeness", "--model", "opus", "--model", "sonnet", "-p", "hi",
        ])
        .expect("legacy parses a repeated --model");
        assert_eq!(model.model.as_deref(), Some("sonnet"), "last wins");
        assert_eq!(model.prompt_text(), "hi");

        // `-p` is a SetTrue, which has its own self-conflict arm in clap's
        // parser (`parser.rs:1252`) -- the Command-level switch must cover it.
        let print = Options::try_parse_from(["codeness", "-p", "-p", "hello"])
            .expect("legacy parses -p -p");
        assert!(print.print);
        assert_eq!(print.prompt_text(), "hello");

        // A Set with an explicit value, the third clap action shape.
        let effort = Options::try_parse_from([
            "codeness", "--effort", "low", "--effort", "high", "-p", "hi",
        ])
        .expect("legacy parses a repeated --effort");
        assert_eq!(effort.effort.as_deref(), Some("high"));

        // And the shapes the r50 audit listed as rejected: these used to be
        // `error: the argument '--x' cannot be used multiple times` on the real
        // binary (`.loop/r51-lanes/r51-before-argv.txt`).
        for argv in [
            vec!["--max-turns", "1", "--max-turns", "2", "-p", "hi"],
            vec!["--provider", "openai", "--provider", "gemini", "-p", "hi"],
            vec![
                "--output-format",
                "json",
                "--output-format",
                "text",
                "-p",
                "hi",
            ],
            vec![
                "--permission-mode",
                "plan",
                "--permission-mode",
                "default",
                "-p",
                "hi",
            ],
            vec!["-r", "a", "-r", "b", "-p", "hi"],
            vec!["--worktree", "a", "--worktree", "b"],
            vec!["--debug", "x", "--debug", "y", "-p", "hi"],
            vec!["--system-prompt", "a", "--system-prompt", "b"],
            vec!["--settings", "a.json", "--settings", "b.json", "-p", "hi"],
        ] {
            let mut full = vec!["codeness"];
            full.extend(argv.iter().copied());
            assert!(
                Options::try_parse_from(full).is_ok(),
                "legacy parses a repeated {argv:?}"
            );
        }
    }

    /// THE GUARD RAIL for D1: `args_override_self` is a Command-level switch, so
    /// it must NOT turn the list flags into last-wins flags. clap gates the
    /// override check inside the `Set`/`SetTrue`/`SetFalse` arms
    /// (`clap_builder-4.6.7/src/parser/parser.rs:1209,1252,1273`) and the
    /// `Append` arm (`:1230`) has none, which is what makes this safe -- this
    /// test is the proof, not the reading.
    #[test]
    fn repeated_list_flags_still_accumulate_after_the_scalar_relaxation() {
        let options = Options::try_parse_from([
            "codeness",
            "--add-dir",
            "one",
            "--add-dir",
            "two",
            "three",
            "--allowed-tools",
            "Read",
            "--allowed-tools",
            "Edit",
            "--disallowed-tools",
            "Write",
            "--plugin-dir",
            "p1",
            "--plugin-dir",
            "p2",
            "--mcp-config",
            "a.json",
            "--mcp-config",
            "b.json",
            "--tools",
            "Bash",
            "--tools",
            "Glob",
            "-p",
            "hello",
        ])
        .expect("variadic flags still parse");
        assert_eq!(
            options.add_dir,
            [
                PathBuf::from("one"),
                PathBuf::from("two"),
                PathBuf::from("three")
            ],
            "a variadic still swallows the following bare words"
        );
        assert_eq!(options.allowed_tools, ["Read", "Edit"]);
        assert_eq!(options.disallowed_tools, ["Write"]);
        assert_eq!(
            options.plugin_dir,
            [PathBuf::from("p1"), PathBuf::from("p2")]
        );
        assert_eq!(
            options.mcp_config,
            vec!["a.json".to_owned(), "b.json".to_owned()]
        );
        assert_eq!(options.tools, ["Bash", "Glob"]);
        assert_eq!(options.prompt_text(), "hello", "the prompt survived");
    }

    /// The other half of the guard: the prompt arity fix that landed the day
    /// before this lane opened must not be relaxed by `args_override_self`
    /// either. Legacy exits 1 with `too many arguments. Expected 1 argument but
    /// got 2.` (measured on commander 13.1.0 in the same oracle run).
    #[test]
    fn the_positional_arity_still_holds_after_the_scalar_relaxation() {
        assert!(
            Options::try_parse_from(["codeness", "hello", "there"]).is_err(),
            "args_override_self is about options, not the [prompt] positional"
        );
        assert!(Options::try_parse_from(["codeness", "-p", "hello", "there"]).is_err());
        assert!(Options::try_parse_from(["codeness", "-p", "-p", "one quoted prompt"]).is_ok());
    }

    // ---------------------------------------------------------------------
    // D3 — --permission-mode spelling domain
    // ---------------------------------------------------------------------

    /// Legacy's `.choices(PERMISSION_MODES)` (`src/main.tsx:994`) is an exact
    /// allow-list, and this CLI used to accept three kebab-case spellings that
    /// are not in it -- a permission control failing OPEN on a typo. Measured on
    /// commander 13.1.0: `accept-edits`, `bypass-permissions` and `dont-ask` all
    /// produce `error: option '--permission-mode <mode>' argument 'x' is
    /// invalid. Allowed choices are acceptEdits, bypassPermissions, default,
    /// dontAsk, plan.`
    #[test]
    fn kebab_permission_mode_spellings_legacy_rejects_are_rejected() {
        for rejected in [
            "accept-edits",
            "bypass-permissions",
            "dont-ask",
            "AcceptEdits",
            "accept_edits",
            "PLAN",
            "",
        ] {
            let parsed =
                Options::try_parse_from(["codeness", "--permission-mode", rejected, "-p", "hi"]);
            assert!(
                parsed.is_err(),
                "legacy rejects {rejected:?}; clap accepted {parsed:?}",
            );
        }
        // The five legacy spellings, plus this port's own `auto` (see the
        // FromStr doc: kept because two tests outside this file depend on it).
        for (accepted, expected) in [
            ("default", PermissionMode::Default),
            ("acceptEdits", PermissionMode::AcceptEdits),
            ("bypassPermissions", PermissionMode::BypassPermissions),
            ("dontAsk", PermissionMode::DontAsk),
            ("plan", PermissionMode::Plan),
            ("auto", PermissionMode::Auto),
        ] {
            let options = Options::try_parse_from(["codeness", "--permission-mode", accepted])
                .unwrap_or_else(|error| panic!("{accepted} must parse: {error}"));
            assert_eq!(options.permission_mode, Some(expected));
        }
    }

    // ---------------------------------------------------------------------
    // D2 — --effort normalisation at the parse layer
    // ---------------------------------------------------------------------

    #[test]
    fn effort_argv_is_lowercased_and_membership_checked_per_occurrence() {
        for (raw, expected) in [
            ("HIGH", "high"),
            ("XHIGH", "xhigh"),
            ("Max", "max"),
            ("MEDIUM", "medium"),
            ("low", "low"),
            ("NoNe", "none"),
            ("AUTO", "auto"),
        ] {
            let options =
                Options::try_parse_from(["codeness", "--effort", "high", "--effort", raw]).unwrap();
            assert_eq!(options.effort.as_deref(), Some(expected));
        }
        for rejected in ["bogus", "unset", "", "  none  ", "auto ", "highest"] {
            for (first, last) in [(rejected, "Auto"), ("NONE", rejected)] {
                assert!(
                    Options::try_parse_from(["codeness", "--effort", first, "--effort", last])
                        .is_err(),
                    "invalid occurrence must be refused: {first:?}, {last:?}"
                );
            }
        }
    }

    // ---------------------------------------------------------------------
    // D4 — -v / -V / --version shapes
    // ---------------------------------------------------------------------

    /// Legacy declares `.version(..., '-v, --version', ...)`
    /// (`src/main.tsx:3814`), which REPLACES commander's default
    /// `-V, --version`. Measured against commander 13.1.0 with that declaration:
    /// `-v -p hi` prints the version (exit 0) and `-V -p hi` fails with
    /// `error: unknown option '-V'`. Before this lane the Rust CLI had it
    /// exactly backwards: `-v -p hi` errored `unexpected argument '-v'` and
    /// `-V -p hi` printed a version and exited 0.
    #[test]
    fn the_version_short_is_lowercase_v_and_uppercase_v_is_unknown() {
        // `-v` anywhere in argv raises clap's DisplayVersion, like commander's
        // version handler exiting during parse.
        for argv in [
            vec!["-v"],
            vec!["-v", "-p", "hi"],
            vec!["--version", "-p", "hi"],
            vec!["--version", "--model", "opus"],
            vec!["-p", "hi", "--version"],
        ] {
            let error = version_text(argv.as_slice());
            assert!(
                error.contains(COMMANDER_VERSION_LINE.as_str()),
                "`{argv:?}` must print the commander version line, got {error}"
            );
        }

        // `-V` is not a spelling legacy knows.
        let upper = Options::try_parse_from(["codeness", "-V", "-p", "hi"]).unwrap_err();
        assert!(
            matches!(upper.kind(), clap::error::ErrorKind::UnknownArgument),
            "-V must be an unknown argument, got {:?}",
            upper.kind()
        );
        let text = upper.to_string();
        // clap's own wording is `unexpected argument '-V' found` (legacy's
        // commander says `unknown option '-V'`); the rc and the rejection are
        // what match, not the sentence.
        assert!(
            text.contains("unexpected argument") && text.contains("-V"),
            "got {text}"
        );
        assert!(
            !text.contains("CodeNess Legacy") && !text.contains("Claude Code"),
            "-V must not print a version: {text}"
        );
    }

    /// clap renders `ArgAction::Version` through `Command::write_version_err`
    /// (`clap_builder-4.6.7/src/builder/command.rs:4895-4910,5147`), which is
    /// `"{display_name} {version}\n"` -- so the version string clap holds has to
    /// BE legacy's commander label, and the `{display_name} ` prefix is the one
    /// part of the line that is still NOT legacy's. Pinned here explicitly rather
    /// than glossed over: if the `main.rs` wiring request in
    /// `.loop/r51-lanes/LANE-13-flags.md` lands (print
    /// `Options::command().render_version().trim_end()` instead of the error),
    /// the second assertion below is the one that changes.
    #[test]
    fn the_version_clap_carries_is_legacy_commander_label() {
        use clap::CommandFactory;
        let rendered = Options::command().render_version();
        assert_eq!(
            rendered.trim_end(),
            format!("codeness {}", COMMANDER_VERSION_LINE.as_str()),
            "RESIDUAL: clap prefixes its own display name; legacy's commander prints no prefix"
        );
        let expected = format!("{} (Claude Code)", crate::bootstrap::legacy_version());
        assert_eq!(COMMANDER_VERSION_LINE.as_str(), expected.as_str());
        // Legacy's commander path and its zero-import fast path carry different
        // suffixes; both are now reproduced, and this pins that they differ.
        assert!(crate::bootstrap::version_line().ends_with("(CodeNess Legacy)"));
        assert!(COMMANDER_VERSION_LINE.ends_with("(Claude Code)"));
    }

    /// `--help` must still list the flag, with legacy's wording, after replacing
    /// clap's auto version flag with a declared one.
    #[test]
    fn version_flag_help_uses_legacy_wording_and_legacy_short() {
        use clap::CommandFactory;
        let help = Options::command().term_width(200).render_help().to_string();
        assert!(
            help.contains("-v, --version") && help.contains("Output the version number"),
            "help must show legacy's `-v, --version` with legacy's description: {help}"
        );
        assert!(
            !help.contains("-V, --version") && !help.contains(" -V "),
            "the uppercase short must be gone from help: {help}"
        );
        // A `bool` field with ArgAction::Version is treated as REQUIRED by clap,
        // which made EVERY unrelated argv fail with
        // `the following required argument was not provided: version`. The
        // `Option<bool>` declaration is what avoids it; this is the regression
        // gate for that.
        assert!(
            Options::try_parse_from(["codeness", "-p", "hello"]).is_ok(),
            "the version arg must not become a required argument: {help}"
        );
    }

    /// Unwrap the error of an argv form this test EXPECTS to fail, naming the
    /// argv if it parsed instead.
    fn expect_parse_error(argv: &[&str]) -> clap::Error {
        let mut full = vec!["codeness"];
        full.extend(argv.iter().copied());
        match Options::try_parse_from(full) {
            Err(error) => error,
            Ok(options) => panic!("`{argv:?}` must not parse, got {options:?}"),
        }
    }

    /// `--max-budget-usd`: the accepted set is legacy's `Number(value) > 0`, not
    /// "whatever `f64` parses", and the rejected set carries legacy's own clause.
    ///
    /// Every row was measured through legacy's verbatim declaration under bun
    /// (`.lane/probe/legacy-budget-parse.out`), not reasoned from the source. The
    /// three that a naive `.parse::<f64>()` gets WRONG are `0x10` (legacy accepts
    /// as 16), `infinity` and `NaN` (legacy rejects as NaN, Rust parses both).
    #[test]
    fn task_budget_uses_number_coercion_and_requires_a_positive_integer() {
        let accepted: &[(&str, u64)] = &[
            ("100", 100),
            ("1e3", 1000),
            ("0x10", 16),
            (" 5 ", 5),
            ("5.", 5),
        ];
        for (raw, expected) in accepted {
            let options = Options::try_parse_from(["codeness", "--task-budget", raw, "-p", "hi"])
                .unwrap_or_else(|error| panic!("`--task-budget {raw:?}` must parse: {error}"));
            assert_eq!(
                options.task_budget,
                Some(*expected),
                "`--task-budget {raw:?}` parsed to the wrong total"
            );
        }

        let rejected: &[&str] = &["0", "-1", "1.5", "", " ", "abc", "NaN", "Infinity"];
        for raw in rejected {
            let error = expect_parse_error(&["--task-budget", raw, "-p", "hi"]);
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "`--task-budget {raw:?}` failed as {:?}, not as an invalid value",
                error.kind()
            );
            let text = error.to_string();
            assert!(
                text.contains("--task-budget must be a positive integer"),
                "`--task-budget {raw:?}` lost legacy's clause: {text}"
            );
        }
    }

    #[test]
    fn max_budget_usd_follows_number_coercion_not_float_parsing() {
        let accepted: &[(&str, f64)] = &[
            ("5", 5.0),
            ("0.05", 0.05),
            ("5.", 5.0),
            ("05", 5.0),
            ("1e-9", 1e-9),
            (" 5 ", 5.0),
            ("0x10", 16.0),
            ("Infinity", f64::INFINITY),
            ("+5", 5.0),
            (".5", 0.5),
        ];
        for (raw, expected) in accepted {
            let options =
                Options::try_parse_from(["codeness", "--max-budget-usd", raw, "-p", "hi"])
                    .unwrap_or_else(|error| {
                        panic!("`--max-budget-usd {raw:?}` must parse: {error}")
                    });
            assert_eq!(
                options.max_budget_usd,
                Some(*expected),
                "`--max-budget-usd {raw:?}` parsed to the wrong amount"
            );
        }

        let rejected: &[&str] = &[
            "0",
            "-1",
            "-0",
            " ",
            "",
            "abc",
            "NaN",
            "nan",
            "1_000",
            "1,000",
            "infinity",
            "-Infinity",
        ];
        for raw in rejected {
            let error = expect_parse_error(&["--max-budget-usd", raw, "-p", "hi"]);
            assert_eq!(
                error.kind(),
                // clap's kind for a `value_parser` that returns `Err(String)` —
                // the seam legacy's argParser maps onto. (Both `--effort` and
                // `--thinking` land here too; neither asserts the kind, which is
                // why it is pinned once here.)
                clap::error::ErrorKind::ValueValidation,
                "`--max-budget-usd {raw:?}` failed as {:?}, not as an invalid value",
                error.kind()
            );
            let text = error.to_string();
            assert!(
                text.contains("--max-budget-usd must be a positive number greater than 0"),
                "`--max-budget-usd {raw:?}` lost legacy's clause: {text}"
            );
            // The flag must still be named, or the message cannot be acted on.
            assert!(
                text.contains("max-budget-usd"),
                "`--max-budget-usd {raw:?}` message lost the flag: {text}"
            );
        }
    }

    /// The greedy-variadic argv trap is settled (r55 M3-VERDICT); this pins only
    /// that `--max-budget-usd` behaves in BOTH positions, the way commander's
    /// argParser does — measured against the real CLI, where `--max-budget-usd abc
    /// -p hi` and `-p hi --max-budget-usd abc` both exit 1 from `main.tsx:985`.
    #[test]
    fn max_budget_usd_parses_and_rejects_in_both_argv_orders() {
        for argv in [
            vec!["--max-budget-usd", "0.05", "-p", "hi"],
            vec!["-p", "hi", "--max-budget-usd", "0.05"],
        ] {
            let mut full = vec!["codeness"];
            full.extend(argv.iter().copied());
            let options = Options::try_parse_from(full.clone()).expect("both orders must parse");
            assert_eq!(options.max_budget_usd, Some(0.05), "{argv:?}");
            // `prompt_text()` is the one positional, so the flag must not have
            // swallowed `hi` in either position.
            assert_eq!(options.prompt_text(), "hi", "{argv:?}");
        }
        for argv in [
            vec!["--max-budget-usd", "abc", "-p", "hi"],
            vec!["-p", "hi", "--max-budget-usd", "abc"],
        ] {
            let error = expect_parse_error(&argv);
            let text = error.to_string();
            assert!(
                text.contains("--max-budget-usd must be a positive number greater than 0"),
                "{argv:?} did not reach the argParser's own message: {text}"
            );
        }
    }

    /// Absent means "no cap", which is the whole difference between an inert flag
    /// and an enforcement that fires on every run: legacy short-circuits on
    /// `maxBudgetUsd === undefined` (`QueryEngine.ts:972`).
    #[test]
    fn max_budget_usd_absent_is_no_cap() {
        let options = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        assert_eq!(options.max_budget_usd, None);
    }

    /// `Number(string)` must be the grammar, so pin the coercion directly for the
    /// shapes argv parsing above cannot separate (a `value_parser` error text is
    /// the same for every rejection, so a wrong `Infinity`/`hex` rule would only
    /// show here).
    #[test]
    fn js_number_from_string_matches_the_measured_number_table() {
        for (raw, expected) in [
            ("0", 0.0),
            ("-1", -1.0),
            ("0x10", 16.0),
            ("-0x10", -16.0),
            (" 5 ", 5.0),
            ("Infinity", f64::INFINITY),
            ("-Infinity", f64::NEG_INFINITY),
            ("1e-9", 1e-9),
            ("5.", 5.0),
            (".5", 0.5),
            ("05", 5.0),
            ("1e21", 1e21),
        ] {
            let value = js_number_from_string(raw);
            assert_eq!(value, expected, "Number({raw:?})");
        }
        for raw in [
            "abc", "NaN", "nan", "1_000", "1,000", "infinity", "0x", "1.2.3", "5e", "--",
        ] {
            assert!(
                js_number_from_string(raw).is_nan(),
                "Number({raw:?}) must be NaN"
            );
        }
        // Empty and whitespace-only are +0 under `Number()`, NOT NaN — which is
        // why the argParser rejects them through the `<= 0` arm rather than NaN.
        assert_eq!(js_number_from_string(""), 0.0);
        assert_eq!(js_number_from_string(" "), 0.0);
        assert!(js_number_from_string("-0").is_sign_negative());
        assert_eq!(js_number_from_string("-0"), 0.0);
    }

    /// `--sdk-url` graduated in round 143. The declaration half is pinned here:
    /// hidden exactly like legacy's `.hideHelp()` (`src/main.tsx:3867`), takes a
    /// value, and parses in both argv orders so the late-flag/positional
    /// hazard that guarded the old park cannot hide behind clap's grammar.
    #[test]
    fn sdk_url_is_declared_hidden_and_parses_in_both_orders() {
        use clap::CommandFactory;

        let command = Options::command();
        let argument = command
            .get_arguments()
            .find(|argument| argument.get_long() == Some("sdk-url"))
            .expect("`--sdk-url` must be declared once its consumer is wired");
        assert!(
            argument.is_hide_set(),
            "legacy hides `--sdk-url` with `.hideHelp()` (`src/main.tsx:3867`)"
        );

        for argv in [
            vec!["codeness", "--sdk-url", "ws://127.0.0.1/session"],
            vec![
                "codeness",
                "-p",
                "hi",
                "--sdk-url",
                "ws://127.0.0.1/session",
            ],
            vec!["codeness", "--sdk-url=ws://127.0.0.1/session", "-p", "hi"],
        ] {
            let options = Options::try_parse_from(argv.clone()).expect("argv must parse");
            assert_eq!(
                options.sdk_url.as_deref(),
                Some("ws://127.0.0.1/session"),
                "{argv:?}"
            );
            assert!(options.sdk_url_enabled(), "{argv:?}");
        }
    }

    /// `if (sdkUrl)` is JavaScript truthiness: the empty string is falsy and
    /// takes the non-SDK path everywhere (`src/main.tsx:1242`,
    /// `src/cli/print.ts:774`).
    #[test]
    fn empty_sdk_url_is_falsy() {
        let options = Options::try_parse_from(["codeness", "--sdk-url", "", "-p", "hi"])
            .expect("argv must parse");
        assert_eq!(options.sdk_url.as_deref(), Some(""));
        assert!(!options.sdk_url_enabled());
    }

    /// The promotion (`src/main.tsx:1242-1257`): for a truthy sdk URL the
    /// formats default to stream-json only when ABSENT, verbose is forced true,
    /// and print mode turns on. The explicit-format cases are the half a naive
    /// "always overwrite" implementation would get wrong: legacy leaves them
    /// alone so `src/main.tsx:1836` can refuse the conflict.
    #[test]
    fn sdk_url_promotion_defaults_only_absent_formats_and_forces_verbose() {
        let argv = ["codeness", "--sdk-url", "ws://127.0.0.1/session"];
        let owned: Vec<String> = argv.iter().map(|value| (*value).to_owned()).collect();
        let (mut options, explicit) = parse_with_explicit(&owned).expect("argv must parse");
        assert_eq!(
            explicit,
            ExplicitFlags {
                input_format: false,
                output_format: false
            }
        );
        assert!(!options.print);
        assert!(!options.verbose);
        options.apply_sdk_url_defaults(explicit);
        assert_eq!(options.input_format, InputFormat::StreamJson);
        assert_eq!(options.output_format, OutputFormat::StreamJson);
        assert!(options.verbose);
        assert!(options.print);

        // Explicit formats survive the promotion, including the invalid pair
        // the `main.tsx:1836` refusal exists for.
        let argv = [
            "codeness",
            "--sdk-url",
            "ws://127.0.0.1/session",
            "--input-format",
            "text",
            "--output-format",
            "stream-json",
        ];
        let owned: Vec<String> = argv.iter().map(|value| (*value).to_owned()).collect();
        let (mut options, explicit) = parse_with_explicit(&owned).expect("argv must parse");
        assert_eq!(
            explicit,
            ExplicitFlags {
                input_format: true,
                output_format: true
            }
        );
        options.apply_sdk_url_defaults(explicit);
        assert_eq!(options.input_format, InputFormat::Text);
        assert_eq!(options.output_format, OutputFormat::StreamJson);
        assert!(options.verbose);
        assert!(options.print);
    }

    /// A run without `--sdk-url` is untouched by the promotion, so the helper
    /// cannot leak stream-json/verbose/print into ordinary invocations.
    #[test]
    fn sdk_url_promotion_is_inert_without_the_flag() {
        let argv = ["codeness", "-p", "hi"];
        let owned: Vec<String> = argv.iter().map(|value| (*value).to_owned()).collect();
        let (mut options, explicit) = parse_with_explicit(&owned).expect("argv must parse");
        let before = (options.input_format, options.output_format, options.verbose);
        options.apply_sdk_url_defaults(explicit);
        assert_eq!(
            (options.input_format, options.output_format, options.verbose),
            before
        );
        assert!(options.print);
    }

    /// `--prefill <text>` graduated with its consumer (lane r92-prefill). The
    /// parse half is pinned here; the seeding half is
    /// `tty::prefill_tests::*` (legacy's truthiness gate and trim) and the
    /// binary-level acceptance is in `tests/cli_fixture.rs`.
    #[test]
    fn prefill_parses_as_a_hidden_single_value_option_in_both_orders() {
        use clap::CommandFactory;

        let command = Options::command();
        let argument = command
            .get_arguments()
            .find(|argument| argument.get_long() == Some("prefill"))
            .expect("`--prefill` must be declared");
        assert!(
            argument.is_hide_set(),
            "legacy hides `--prefill` with `.hideHelp()` (`src/main.tsx:994`)"
        );

        for argv in [
            ["codeness", "--prefill", "draft", "-p", "hi"],
            ["codeness", "-p", "hi", "--prefill", "draft"],
        ] {
            let options = Options::try_parse_from(argv).expect("argv must parse");
            assert_eq!(options.prefill.as_deref(), Some("draft"), "{argv:?}");
            assert!(options.print, "{argv:?}");
        }

        // Commander silently last-wins on a repeated non-collection option, and
        // this parser's `args_override_self` reproduces that.
        let repeated = Options::try_parse_from([
            "codeness",
            "--prefill",
            "first",
            "--prefill",
            "second",
            "-p",
            "hi",
        ])
        .expect("argv must parse");
        assert_eq!(repeated.prefill.as_deref(), Some("second"));

        // An explicitly empty value is PRESENT (`Some("")`), not absent: legacy's
        // `if (options.prefill)` falsiness gate is the consumer's job
        // (`tty::prefill_input`), not the parser's.
        let empty = Options::try_parse_from(["codeness", "--prefill", "", "-p", "hi"])
            .expect("argv parses");
        assert_eq!(empty.prefill.as_deref(), Some(""));

        // A missing value is a parse error, as in commander.
        let error = expect_parse_error(&["--prefill"]);
        assert!(
            error.to_string().contains("a value is required"),
            "missing value lost clap's rejection: {error}"
        );
    }

    /// `--advisor <model>` (`src/main.tsx:3819-3821`): legacy's hidden
    /// required-value option, declared with the worktree flags. The
    /// `tengu_sage_compass` gate and the model validation are
    /// `commands::apply_advisor_flag`'s; this pins the parse contract it reads.
    #[test]
    fn advisor_is_a_hidden_required_value_option_with_commander_value_rules() {
        use clap::CommandFactory;

        let command = Options::command();
        let argument = command
            .get_arguments()
            .find(|argument| argument.get_long() == Some("advisor"))
            .expect("`--advisor` must be declared");
        assert!(
            argument.is_hide_set(),
            "legacy hides it with `.hideHelp()` (`src/main.tsx:3820`)"
        );
        assert_eq!(
            argument
                .get_value_names()
                .expect("`--advisor` takes a value")
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["model"],
            "legacy spells the value `<model>`, not clap's upper-case default"
        );

        // Absent stays absent.
        let absent = Options::try_parse_from(["codeness", "-p", "hi"]).expect("argv must parse");
        assert_eq!(absent.advisor, None);

        // Both value spellings, in both argv orders, like every other value flag.
        for argv in [
            vec!["codeness", "--advisor", "opus", "-p", "hi"],
            vec!["codeness", "-p", "hi", "--advisor", "opus"],
            vec!["codeness", "--advisor=opus", "-p", "hi"],
        ] {
            let options = Options::try_parse_from(argv.clone()).expect("argv must parse");
            assert_eq!(options.advisor.as_deref(), Some("opus"), "{argv:?}");
            assert!(options.print, "{argv:?}");
        }

        // `--advisor=` is PRESENT and empty (measured on commander 13.1.0 with
        // legacy's exact declaration); legacy's `if (advisorOption)` is the
        // consumer gate that turns it into "no advisor".
        let empty =
            Options::try_parse_from(["codeness", "--advisor=", "-p", "hi"]).expect("argv parses");
        assert_eq!(empty.advisor.as_deref(), Some(""));

        // Commander's required-value scanner takes the NEXT token even when it
        // looks like an option (`--advisor --print hi` yields advisor
        // "--print"); clap needs `allow_hyphen_values` to match, and the same
        // argv must therefore NOT set `--print`.
        let greedy = Options::try_parse_from(["codeness", "--advisor", "--print", "hi"])
            .expect("argv parses");
        assert_eq!(greedy.advisor.as_deref(), Some("--print"));
        assert!(!greedy.print);

        // A missing value is a parse error, as for every required-value flag
        // here (clap's wording; `--prefill` above pins the same shape).
        let error = expect_parse_error(&["--advisor"]);
        assert!(
            error.to_string().contains("a value is required"),
            "missing value lost clap's rejection: {error}"
        );
    }

    /// The version text a `-v`/`--version` run produces, which clap delivers as a
    /// `DisplayVersion` error rather than a value.
    fn version_text(argv: &[&str]) -> String {
        expect_parse_error(argv).to_string()
    }

    // ---------------------------------------------------------------------
    // Audit: parsed-but-unconsumed flags (--debug family, --verbose)
    // ---------------------------------------------------------------------

    /// `isDebugMode()` (`src/utils/debug.ts:44-57`) is a four-way OR over
    /// argv spellings, not a read of one field: `--debug`/`-d` (bare or
    /// filtered), `--debug-to-stderr` (via `isDebugToStdErr`), a
    /// `--debug=` spelling, or `--debug-file` present at all. Before
    /// `debug_enabled` existed, `main.rs` read none of the three fields
    /// for the main session, so every one of these argv shapes parsed
    /// and then silently did nothing.
    #[test]
    fn debug_enabled_matches_legacy_is_debug_mode() {
        let cases: &[(&[&str], bool)] = &[
            (&["-p", "hi"], false),
            (&["-d", "-p", "hi"], true),
            (&["--debug", "-p", "hi"], true),
            (&["--debug=api,hooks", "-p", "hi"], true),
            (&["--debug-to-stderr", "-p", "hi"], true),
            (&["--debug-file", "d.log", "-p", "hi"], true),
            // `--mcp-debug` alone must NOT enable the debug log: legacy
            // traces no consumer for it, so it stays inert-but-accepted.
            (&["--mcp-debug", "-p", "hi"], false),
            // Debug flags compose: stderr routing + a file both on.
            (
                &["--debug-to-stderr", "--debug-file", "d.log", "-p", "hi"],
                true,
            ),
        ];
        for (argv, expected) in cases {
            let mut full = vec!["codeness"];
            full.extend(argv.iter().copied());
            let options = Options::try_parse_from(full)
                .unwrap_or_else(|error| panic!("`{argv:?}` must parse: {error}"));
            assert_eq!(
                options.debug_enabled(),
                *expected,
                "`{argv:?}`: isDebugMode must be {expected}"
            );
        }
    }

    /// The filter accessor returns the stored value verbatim, including
    /// the bare-flag `Some("")` ("on, no filter"). It does NOT reproduce
    /// `getDebugFilter`'s `--debug=`-only spelling rule — clap cannot
    /// tell the spellings apart after parsing, and the doc comment on
    /// `debug_filter` records that instead of pretending otherwise.
    #[test]
    fn debug_filter_returns_the_stored_value_verbatim() {
        let bare = Options::try_parse_from(["codeness", "--debug", "-p", "hi"]).unwrap();
        assert_eq!(bare.debug_filter(), Some(""));
        let filtered =
            Options::try_parse_from(["codeness", "--debug=!1p,!file", "-p", "hi"]).unwrap();
        assert_eq!(filtered.debug_filter(), Some("!1p,!file"));
        let off = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        assert_eq!(off.debug_filter(), None);
        // `--debug-file` enables debug without supplying a filter.
        let file =
            Options::try_parse_from(["codeness", "--debug-file", "d.log", "-p", "hi"]).unwrap();
        assert!(file.debug_enabled());
        assert_eq!(file.debug_filter(), None);
    }

    /// `options.verbose ?? getGlobalConfig().verbose` (`main.tsx:1133`):
    /// the flag can only force verbose ON, never off, and absence defers
    /// to config. A valueless `bool` encodes exactly that as an OR —
    /// there is no argv shape that turns a config-`true` off.
    #[test]
    fn effective_verbose_folds_flag_over_config_like_legacy() {
        let absent = Options::try_parse_from(["codeness", "-p", "hi"]).unwrap();
        assert!(!absent.effective_verbose(false));
        assert!(absent.effective_verbose(true));
        let present = Options::try_parse_from(["codeness", "--verbose", "-p", "hi"]).unwrap();
        assert!(present.effective_verbose(false));
        assert!(present.effective_verbose(true));
    }

    /// Pins `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` for one test: the env is
    /// process-global, so one lock serialises the flips and the guard restores
    /// the previous value on drop — the discipline `api.rs`'s
    /// `ExtraBodyEnvGuard` uses for `CLAUDE_CODE_EXTRA_BODY`.
    static RESUME_INTERRUPTED_TURN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ResumeInterruptedTurnEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl ResumeInterruptedTurnEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let lock = RESUME_INTERRUPTED_TURN_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var_os(RESUME_INTERRUPTED_TURN_ENV);
            match value {
                // SAFETY: `RESUME_INTERRUPTED_TURN_ENV_LOCK` serialises every
                // flip of this variable in this module, and the guard restores
                // it on drop.
                Some(value) => unsafe { std::env::set_var(RESUME_INTERRUPTED_TURN_ENV, value) },
                None => unsafe { std::env::remove_var(RESUME_INTERRUPTED_TURN_ENV) },
            }
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for ResumeInterruptedTurnEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                // SAFETY: the lock the flip took is still held by `self`, so no
                // other test in this module can observe the restore.
                Some(value) => unsafe { std::env::set_var(RESUME_INTERRUPTED_TURN_ENV, value) },
                None => unsafe { std::env::remove_var(RESUME_INTERRUPTED_TURN_ENV) },
            }
        }
    }

    /// An absent `CLAUDE_CODE_RESUME_INTERRUPTED_TURN` is legacy's
    /// `undefined`, and `if (... && resumeInterruptedTurnEnv)` is false with it
    /// (`src/cli/print.ts:1171-1177`): the interrupted prompt stays in the
    /// transcript and is NOT re-offered.
    #[test]
    fn resume_interrupted_turn_env_unset_does_not_reoffer_the_prompt() {
        assert_eq!(
            RESUME_INTERRUPTED_TURN_ENV, "CLAUDE_CODE_RESUME_INTERRUPTED_TURN",
            "the env name is the SDK contract legacy reads at `print.ts:1171`"
        );
        let _env = ResumeInterruptedTurnEnvGuard::set(None);
        assert!(
            !resume_interrupted_turn_from(None),
            "an absent value must resolve to off, not to legacy's `undefined`-is-truthy mistake"
        );
        assert!(
            !resume_interrupted_turn_enabled(),
            "the resolved gate must stay off when the process env has no value"
        );
    }

    /// Every `isEnvTruthy` spelling (`src/utils/envUtils.ts:32-37`) turns the
    /// auto-resume on, including the trimmed/lower-cased forms.
    #[test]
    fn resume_interrupted_turn_env_truthy_spellings_reoffer_the_prompt() {
        for value in [
            "1", "true", "yes", "on", "TRUE", "True", "YES", "ON", " 1 ", "  on  ",
        ] {
            let _env = ResumeInterruptedTurnEnvGuard::set(Some(value));
            assert_eq!(
                resume_interrupted_turn_from(Some(value)),
                config::is_env_truthy(value),
                "{value:?} must resolve exactly as `config::is_env_truthy` does"
            );
            assert!(
                resume_interrupted_turn_from(Some(value)),
                "{value:?} is an isEnvTruthy spelling and must offer the prompt"
            );
            assert!(
                resume_interrupted_turn_enabled(),
                "{value:?} in the process env must be read as ON by the resolved gate"
            );
        }
    }

    /// A value outside the allowlist — the `isEnvDefinedFalsy` spellings, an
    /// empty/blank string, or junk — is treated as unset: off, with the prompt
    /// left alone. (Legacy's plain string truthiness would read these as ON;
    /// that divergence is documented on [`resume_interrupted_turn_from`].)
    #[test]
    fn resume_interrupted_turn_env_invalid_value_is_treated_as_unset() {
        for value in [
            "", "0", "false", "no", "off", "FALSE", "  ", "banana", "2", "enabled", "y", "truthy",
        ] {
            let _env = ResumeInterruptedTurnEnvGuard::set(Some(value));
            assert!(
                !resume_interrupted_turn_from(Some(value)),
                "{value:?} is not an isEnvTruthy spelling and must resolve to off"
            );
            assert!(
                !resume_interrupted_turn_enabled(),
                "{value:?} in the process env must read as unset, not as ON"
            );
        }
    }

    /// Pins one of the ENV-GATES variables (`CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES`,
    /// `CLAUDE_CODE_REMOTE`) for one test: the env is process-global, so one lock
    /// serialises the flips and the guard restores the previous value on drop —
    /// the same discipline `RESUME_INTERRUPTED_TURN_ENV_LOCK` uses above.
    static ENV_GATES_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvGateGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGateGuard {
        fn set(name: &'static str, value: Option<&str>) -> Self {
            let lock = ENV_GATES_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var_os(name);
            match value {
                // SAFETY: `ENV_GATES_LOCK` serialises every flip of these two
                // variables in this module, and the guard restores it on drop.
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
            Self {
                name,
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvGateGuard {
        fn drop(&mut self) {
            match &self.previous {
                // SAFETY: the lock the flip took is still held by `self`, so no
                // other test in this module can observe the restore.
                Some(value) => unsafe { std::env::set_var(self.name, value) },
                None => unsafe { std::env::remove_var(self.name) },
            }
        }
    }

    /// `src/main.tsx:1232` is `includePartialMessages || isEnvTruthy(process.env
    /// .CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES)`, so the env table is exactly
    /// `isEnvTruthy`'s (`src/utils/envUtils.ts:32-37`): `"1"` enables partial
    /// output WITHOUT the flag, `"0"` and `"banana"` do not, unset does not, and
    /// the flag can only add ON.
    #[test]
    fn include_partial_messages_env_gate_matches_the_isenvtruthy_table() {
        assert_eq!(
            INCLUDE_PARTIAL_MESSAGES_ENV, "CLAUDE_CODE_INCLUDE_PARTIAL_MESSAGES",
            "the env name is the one legacy reads at `src/main.tsx:1232`"
        );
        // unset: the flag alone decides.
        assert!(!effective_include_partial_messages_from(false, None));
        assert!(effective_include_partial_messages_from(true, None));
        // "1" / "true": ON without the flag — the gap this gate closes.
        assert!(effective_include_partial_messages_from(false, Some("1")));
        assert!(effective_include_partial_messages_from(false, Some("true")));
        assert!(effective_include_partial_messages_from(
            false,
            Some(" TRUE ")
        ));
        // "0" / "banana" / "": OFF — and unable to turn a FLAG on run off.
        assert!(!effective_include_partial_messages_from(false, Some("0")));
        assert!(!effective_include_partial_messages_from(
            false,
            Some("banana")
        ));
        assert!(!effective_include_partial_messages_from(false, Some("")));
        assert!(effective_include_partial_messages_from(true, Some("0")));
        assert!(effective_include_partial_messages_from(
            true,
            Some("banana")
        ));
        // Same table as `config::is_env_truthy`, value for value.
        for value in [None, Some("1"), Some("0"), Some("true"), Some("banana")] {
            assert_eq!(
                effective_include_partial_messages_from(false, value),
                value.is_some_and(config::is_env_truthy),
                "{value:?} must resolve exactly as `config::is_env_truthy` does"
            );
        }
    }

    /// The process-env wrapper is the seam the `main.rs` patch calls, so the same
    /// five raw values are pinned through it with the variable really set.
    #[test]
    fn include_partial_messages_gate_reads_the_process_env() {
        for (value, expected) in [
            (None, false),
            (Some("1"), true),
            (Some("0"), false),
            (Some("true"), true),
            (Some("banana"), false),
        ] {
            let _env = EnvGateGuard::set(INCLUDE_PARTIAL_MESSAGES_ENV, value);
            assert_eq!(
                effective_include_partial_messages(false),
                expected,
                "{value:?} in the process env must read as {expected}"
            );
            assert!(
                effective_include_partial_messages(true),
                "{value:?}: the CLI flag always enables partial output"
            );
        }
    }

    /// `src/main.tsx:1237` is `includeHookEvents || isEnvTruthy(process.env
    /// .CLAUDE_CODE_REMOTE)`, and without it only `SessionStart`/`Setup` are
    /// emitted — so a remote/CCR session that set the env but no flag must be ON
    /// here, while `"0"` and junk stay on the always-on set.
    #[test]
    fn remote_env_gate_matches_the_isenvtruthy_table() {
        assert_eq!(
            REMOTE_ENV, "CLAUDE_CODE_REMOTE",
            "the env name is the one legacy reads at `src/main.tsx:1237`"
        );
        // unset: the flag alone decides.
        assert!(!all_hook_events_from(false, None));
        assert!(all_hook_events_from(true, None));
        // "1" / "true": ON without the flag — the CCR hole this gate closes.
        assert!(all_hook_events_from(false, Some("1")));
        assert!(all_hook_events_from(false, Some("true")));
        assert!(all_hook_events_from(false, Some(" True ")));
        // "0" / "banana" / "": OFF, and unable to turn a FLAG on run off.
        assert!(!all_hook_events_from(false, Some("0")));
        assert!(!all_hook_events_from(false, Some("banana")));
        assert!(!all_hook_events_from(false, Some("")));
        assert!(all_hook_events_from(true, Some("0")));
        assert!(all_hook_events_from(true, Some("banana")));
        // Same table as `config::is_env_truthy`, value for value.
        for value in [None, Some("1"), Some("0"), Some("true"), Some("banana")] {
            assert_eq!(
                all_hook_events_from(false, value),
                value.is_some_and(config::is_env_truthy),
                "{value:?} must resolve exactly as `config::is_env_truthy` does"
            );
        }
    }

    /// V-PARSER-VALUE: commander's `option.required` rule — the NEXT token is
    /// the value even when it is option-shaped (`commander@13.1.0/lib/command.js`
    /// `parseOptions`: `const value = args.shift()`). Pinned on the values the
    /// scanner hands over, including the short alias, the `--` edge, the
    /// variadic stop rule, and the optional-value branch that must NOT swallow.
    #[test]
    fn commander_value_consumption_takes_option_shaped_tokens_when_required() {
        let options = Options::try_parse_from(["codeness", "--agent", "--version"]).unwrap();
        assert_eq!(options.agent.as_deref(), Some("--version"));
        let options = Options::try_parse_from(["codeness", "--model", "--version"]).unwrap();
        assert_eq!(options.model.as_deref(), Some("--version"));
        let options = Options::try_parse_from(["codeness", "--agent", "-1"]).unwrap();
        assert_eq!(options.agent.as_deref(), Some("-1"));
        // `--help` is a clap built-in action; commander still swallows it here.
        let options = Options::try_parse_from(["codeness", "--agent", "--help"]).unwrap();
        assert_eq!(options.agent.as_deref(), Some("--help"));
        let options = Options::try_parse_from(["codeness", "-n", "--version"]).unwrap();
        assert_eq!(options.session_name.as_deref(), Some("--version"));
        // commander takes `--` as the value when it is in value position.
        let options = Options::try_parse_from(["codeness", "--agent", "--"]).unwrap();
        assert_eq!(options.agent.as_deref(), Some("--"));
        // Variadic: the first value is unconditional...
        let options = Options::try_parse_from(["codeness", "--tools", "--version"]).unwrap();
        assert_eq!(options.tools, vec!["--version".to_owned()]);
        // ...but a later option-shaped token stops the run and parses as itself.
        let error =
            Options::try_parse_from(["codeness", "--tools", "Read", "--version"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        // Optional value: `--debug` leaves `--version` alone (commander's
        // `option.optional` branch requires `!maybeOption(next)`).
        let error = Options::try_parse_from(["codeness", "--debug", "--version"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    /// Every value-taking option must follow that rule, not just the four names
    /// the end-to-end fixture spells out. Iterating clap's own metadata keeps a
    /// newly added `#[arg]` from regressing silently: a required option that
    /// still rejects an option-shaped value surfaces as `UnknownArgument`
    /// naming the sentinel. Value-domain parsers may legitimately reject the
    /// sentinel (`InvalidValue`), which still proves the token reached them.
    #[test]
    fn every_required_option_consumes_an_option_shaped_value() {
        use clap::CommandFactory;

        let command = Options::command();
        let sentinel = "--value-sentinel";
        let mut checked: Vec<String> = Vec::new();
        for arg in command.get_arguments() {
            if arg.get_index().is_some() || !arg.get_action().takes_values() {
                continue;
            }
            let Some(pending) = value_next_for(arg) else {
                continue;
            };
            if pending.kind != ValueNext::Required {
                continue;
            }
            let Some(long) = arg.get_long() else {
                continue;
            };
            let argv = vec![
                "codeness".to_owned(),
                format!("--{long}"),
                sentinel.to_owned(),
            ];
            if let Err(error) = Options::try_parse_from(argv) {
                assert_ne!(
                    error.kind(),
                    clap::error::ErrorKind::UnknownArgument,
                    "--{long} must take {sentinel} as its value, got: {error}"
                );
            }
            checked.push(long.to_owned());
        }
        for expected in ["agent", "model", "input-format", "tools", "add-dir"] {
            assert!(
                checked.iter().any(|name| name == expected),
                "expected {expected} among required value options: {checked:?}"
            );
        }
        assert!(
            checked.len() >= 30,
            "metadata sweep found only {} required value options: {checked:?}",
            checked.len()
        );
    }

    /// The process-env wrapper behind the `emit_hooks` call site, pinned with the
    /// variable really set.
    #[test]
    fn all_hook_events_gate_reads_the_process_env() {
        for (value, expected) in [
            (None, false),
            (Some("1"), true),
            (Some("0"), false),
            (Some("true"), true),
            (Some("banana"), false),
        ] {
            let _env = EnvGateGuard::set(REMOTE_ENV, value);
            assert_eq!(
                all_hook_events_requested(false),
                expected,
                "{value:?} in the process env must read as {expected}"
            );
            assert!(
                all_hook_events_requested(true),
                "{value:?}: --include-hook-events always enables every hook event"
            );
        }
    }
}
