//! Per-subcommand help for the Rust-only verbs that printed clap's generic
//! `[ARGS]...` stub — lane r55c-verbs.
//!
//! This is a SEPARATE file from `cli_subcommand_help_fixture.rs` on purpose: that
//! one is r55b-cli's and is being resumed, and two lanes appending to one test file
//! is the collision this project keeps hitting. Same harness shape though — the
//! pattern is `95f8843`/`03c11ed`, not a new mechanism.
//!
//! ## Why these assertions differ in kind from r55b-cli's five
//!
//! r55b-cli's five verbs are legacy's, so its fixture asserts BYTE EQUALITY against
//! captured legacy output. The nine verbs here have no legacy counterpart, so there
//! is nothing to be byte-equal TO. What this file pins instead is the three things
//! that make the text honest:
//!
//! 1. `--help`/`-h` reach the ported renderer at rc 0 instead of clap's stub (the
//!    attribute is doing its job);
//! 2. every block carries the "CodeNess (Rust) extension" disclosure, so shipped help
//!    never implies parity (the failure mode this whole round is fighting — here it
//!    would ship to users);
//! 3. no block reuses commander's wording `Display help for command`, which would
//!    mimic the SHAPE of legacy bytes while the bytes are actually authored here.
//!
//! The expected text is restated here rather than imported, so editing production
//! help silently is impossible: it has to be changed in both places deliberately.
//!
//! ## Provenance of the classification (measured, not argued)
//!
//! `codeness-legacy <verb> --help` for each of these nine produced 8491 bytes that are
//! byte-identical to legacy's TOP-LEVEL help and to the same output for a control
//! verb (`zzz-not-a-verb`) that exists nowhere in the source — commander's
//! unknown-command path. Captures, hashes and the validation run against the
//! pre-existing 338-byte auth golden are in
//! `.loop/r55c-verbs/MANIFEST.txt`.

use std::process::Command;

const VERBS: &str =
    "status context permissions effort add-model remove-model config session worktree";

/// The nine extension verbs answer `--help` and `-h` with the renderer's block on
/// stdout at rc 0, where they previously answered clap's
/// `Usage: codeness.exe <verb> [ARGS]...`.
///
/// This is the gate for the `disable_help_flag = true` attributes on `Status`,
/// `Context`, `Permissions`, `Effort`, `AddModel`, `RemoveModel`, `Config`,
/// `Session` and `Worktree` (`rust/cli_args.rs`) and for their arms in
/// `subcommand_help_text` (`rust/commands.rs`). Drop one attribute and that verb
/// fails here with clap's stub in `left`; the in-process tests in `rust/commands.rs`
/// cannot see that because they call the function directly.
#[test]
fn nine_extension_verbs_print_help_on_both_flag_spellings() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, wanted) in blocks() {
        for spelling in ["--help", "-h"] {
            let out = run(dir.path(), &[verb, spelling]);
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(
                out.status.code(),
                Some(0),
                "`codeness {verb} {spelling}` exited {:?}, stderr={:?}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !stdout.contains("[ARGS]..."),
                "`codeness {verb} {spelling}` still printed clap's stub: {stdout:?}"
            );
            assert_eq!(
                stdout, wanted,
                "`codeness {verb} {spelling}` did not print the pinned block byte-for-byte"
            );
            assert_eq!(
                stdout.len(),
                wanted.len(),
                "`codeness {verb} {spelling}` block length drifted"
            );
        }
    }
}

/// Every block discloses that it describes a Rust extension, and none of them borrows
/// commander's `Display help for command` wording. A block that did would look like a
/// legacy capture to the next reader while actually being authored here.
#[test]
fn every_block_discloses_the_extension_and_mimics_no_legacy_wording() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, wanted) in blocks() {
        assert!(
            wanted.contains("CodeNess (Rust) extension"),
            "`{verb}` help does not disclose that it is a Rust extension: {wanted:?}"
        );
        assert!(
            !wanted.contains("Display help for command"),
            "`{verb}` help reuses commander's exact help-row wording: {wanted:?}"
        );
        assert!(
            !wanted.contains("Usage: codeness-legacy"),
            "`{verb}` help claims the legacy program name it never ran: {wanted:?}"
        );
        let out = run(dir.path(), &[verb, "--help"]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            stdout.contains("CodeNess (Rust) extension"),
            "`codeness {verb} --help` shipped without the disclosure line: {stdout:?}"
        );
    }
}

/// The verbs' real actions are untouched. `disable_help_flag` widens what reaches the
/// handler, so a verb whose action silently BECAME a help print would pass every test
/// above; this is what catches that.
#[test]
fn the_nine_verbs_keep_their_non_help_behaviour() {
    let dir = tempfile::tempdir().unwrap();
    let status = run(dir.path(), &["status"]);
    assert_eq!(
        status.status.code(),
        Some(0),
        "bare `status` must still run"
    );
    let stdout = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(
        stdout.starts_with("CodeNess ") && stdout.contains("working directory:"),
        "bare `status` stopped reporting: {stdout:?}"
    );
    assert!(
        !stdout.starts_with("Usage: codeness status"),
        "bare `status` printed help"
    );

    for verb in [
        "context",
        "permissions",
        "effort",
        "config",
        "session",
        "worktree",
        "add-model",
        "remove-model",
    ] {
        let out = run(dir.path(), &[verb]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            !stdout.starts_with("Usage: codeness "),
            "bare `{verb}` printed the help block instead of running: {stdout:?}"
        );
    }

    // Two verbs with a real no-argument action, asserted positively.
    let permissions = run(dir.path(), &["permissions"]);
    assert_eq!(
        permissions.status.code(),
        Some(0),
        "bare `permissions` must run"
    );
    assert!(
        String::from_utf8_lossy(&permissions.stdout).contains("Permissions"),
        "bare `permissions` lost its summary: {:?}",
        String::from_utf8_lossy(&permissions.stdout)
    );
    let config = run(dir.path(), &["config"]);
    assert_eq!(config.status.code(), Some(0), "bare `config` must run");
    assert!(
        String::from_utf8_lossy(&config.stdout).contains("config directory:"),
        "bare `config` lost its report: {:?}",
        String::from_utf8_lossy(&config.stdout)
    );
}

/// The bare word `help` is NOT a help request on these verbs — it is a positional,
/// and each handler refuses it. Asserted per-verb because the nine share one renderer
/// but nine different grammars; `config help` in particular reaches the handler's own
/// `show|path` match, not a generic arity bail.
#[test]
fn bare_help_word_still_refuses_rather_than_printing_help() {
    let dir = tempfile::tempdir().unwrap();
    for verb in VERBS.split(' ') {
        let out = run(dir.path(), &[verb, "help"]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(1),
            "`codeness {verb} help` exited {:?}, stdout={stdout:?}, stderr={stderr:?}",
            out.status.code()
        );
        assert!(
            stdout.is_empty(),
            "`codeness {verb} help` wrote to stdout: {stdout:?}"
        );
        assert!(
            !stderr.contains("Usage: codeness"),
            "`codeness {verb} help` printed a help block instead of refusing: {stderr:?}"
        );
    }
}

/// Position-insensitivity is INHERITED from the shared scan, not a legacy claim here:
/// `subcommand_help_text` walks every token after the verb, which is what commander
/// does for the five legacy verbs r55b-cli pinned. For these nine there is no legacy
/// behaviour to match (a legacy user gets the top-level help), so this test documents
/// the choice this CLI makes and keeps it uniform with the five.
#[test]
fn help_flag_anywhere_after_the_verb_prints_the_block() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, wanted) in blocks() {
        for argv in [vec![verb, "--help", "extra"], vec![verb, "extra", "--help"]] {
            let out = run(dir.path(), &argv);
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(
                out.status.code(),
                Some(0),
                "`codeness {}` exited {:?}, stderr={:?}",
                argv.join(" "),
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                stdout,
                wanted,
                "`codeness {}` did not print the pinned block",
                argv.join(" ")
            );
        }
    }
}

/// A global `--help` placed BEFORE the verb is this CLI's top-level help, never a
/// verb's own block. The interception lives downstream of clap's global flag, so this
/// asserts the nine attributes did not let a subcommand block leak into the
/// global-help path.
#[test]
fn global_help_before_the_verb_does_not_print_a_subcommand_block() {
    let dir = tempfile::tempdir().unwrap();
    for verb in VERBS.split(' ') {
        let out = run(dir.path(), &["--help", verb]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            out.status.code(),
            Some(0),
            "`codeness --help {verb}` must exit 0"
        );
        for (block_verb, block) in blocks() {
            assert!(
                !stdout.contains(block),
                "`codeness --help {verb}` leaked the `{block_verb}` help block into the top-level help"
            );
        }
    }
}

/// `provider` and `compact` are the tenth and eleventh Rust-only verbs of the
/// set. Since r94-cli they no longer print clap's stub: both variants carry
/// `disable_help_flag` (`rust/cli_args.rs`), and `rust/main.rs` routes
/// `-h`/`--help` to the same renderer `dispatch_command` uses, so each now
/// answers both spellings with its authored block byte-for-byte, exactly like
/// the nine above. `blocks()` carries the two new pairs, and the disclosure
/// test above covers them the same way.
#[test]
fn provider_and_compact_print_their_help_on_both_flag_spellings() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, wanted) in [("provider", PROVIDER_HELP), ("compact", COMPACT_HELP)] {
        for spelling in ["--help", "-h"] {
            let out = run(dir.path(), &[verb, spelling]);
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(
                out.status.code(),
                Some(0),
                "`codeness {verb} {spelling}` exited {:?}, stderr={:?}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !stdout.contains("[ARGS]..."),
                "`codeness {verb} {spelling}` still printed clap's stub: {stdout:?}"
            );
            assert_eq!(
                stdout, wanted,
                "`codeness {verb} {spelling}` did not print the pinned block byte-for-byte"
            );
            assert_eq!(
                stdout.len(),
                wanted.len(),
                "`codeness {verb} {spelling}` block length drifted"
            );
        }
    }
}

fn blocks() -> Vec<(&'static str, &'static str)> {
    vec![
        ("status", STATUS_HELP),
        ("context", CONTEXT_HELP),
        ("permissions", PERMISSIONS_HELP),
        ("effort", EFFORT_HELP),
        ("add-model", ADD_MODEL_HELP),
        ("remove-model", REMOVE_MODEL_HELP),
        ("config", CONFIG_HELP),
        ("session", SESSION_HELP),
        ("worktree", WORKTREE_HELP),
        ("provider", PROVIDER_HELP),
        ("compact", COMPACT_HELP),
    ]
}

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_codeness"))
        .current_dir(dir)
        .env("CODENESS_CONFIG_DIR", dir.join("config"))
        .env_remove("NODE_ENV")
        .args(args)
        .output()
        .expect("the codeness binary runs")
}

// Mirrors of the `rust/commands.rs` blocks, written with explicit `\n` escapes rather
// than multi-line literals — this repo checks sources out with CRLF
// (`core.autocrlf = true`), and an untracked golden under that setting is not
// something a byte comparison should depend on. Same form the auth goldens and
// r55b-cli's five use.

const STATUS_HELP: &str = concat!(
    "Usage: codeness status\n",
    "\n",
    "Report the CLI version, working directory, the most recent Rust-native session for\n",
    "this directory, and the current provider (rust/commands.rs::status_command).\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `status`\n",
    "subcommand, only the interactive `/status` command (src/commands/status/index.ts).\n",
);

const CONTEXT_HELP: &str = concat!(
    "Usage: codeness context\n",
    "\n",
    "Print a token-and-message breakdown and the per-category context-window panel for\n",
    "the most recent Rust-native session for this working directory\n",
    "(rust/commands.rs::context_command). Requires that a session exists for the\n",
    "current directory; it errors if none does.\n",
    "\n",
    "Category token totals come from the provider's count-tokens endpoint when a\n",
    "credential is configured. Without one they stay at legacy's zero (the same\n",
    "both-paths-null behaviour as `/context` when the API cannot answer), and the\n",
    "renderer hides those rows.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `context`\n",
    "subcommand, only the interactive `/context` command (src/commands/context/index.ts).\n",
);

const PERMISSIONS_HELP: &str = concat!(
    "Usage: codeness permissions\n",
    "\n",
    "Print the permission policy this invocation would resolve: first its SHAPE with\n",
    "counts (the read/write/process baselines, plan mode, the dont-ask state, and how many\n",
    "known tools, allowed rules, grant rules, ask rules, denied rules, plan denials and\n",
    "overrides are in force), then the decision each tool name actually reaches. Both come\n",
    "from the same resolver the session uses, so a `permissions.deny` rule in\n",
    "`.claude/settings.json` shows up as `Read: deny`.\n",
    "\n",
    "Two limits, both inherited from the resolver rather than added here: the shape's\n",
    "`read`/`write`/`process` lines are category baselines, so a name-scoped rule moves\n",
    "`Read: deny` and not `read: deny` -- read the second block for what a rule does; and\n",
    "`permissions.defaultMode` is not applied by the resolver at all (recorded in\n",
    "rust/main.rs, `initialPermissionModeFromCLI` step 3), so a settings-chosen mode does\n",
    "not appear in either block. `--permission-mode`, `--tools`, `--allowed-tools` and\n",
    "`--disallowed-tools` cannot be combined with any subcommand, so they never reach this\n",
    "report; `--settings`, `--setting-sources` and `--dangerously-skip-permissions` can,\n",
    "and do.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no\n",
    "`permissions` subcommand, only the interactive `/permissions` command\n",
    "(src/commands/permissions/index.ts).\n",
);

const EFFORT_HELP: &str = concat!(
    "Usage: codeness effort [none|low|medium|high|xhigh|max|auto]\n",
    "\n",
    "With no argument, explain how to set effort. With one, echo the normalised effort\n",
    "override (rust/commands.rs::effort_command). This only reports the override; to\n",
    "apply it for a real request use `--effort LEVEL` on the top-level command, or\n",
    "`/effort LEVEL` in an interactive session.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `effort`\n",
    "subcommand, only the interactive `/effort` command (src/commands/effort/index.ts).\n",
);

const ADD_MODEL_HELP: &str = concat!(
    "Usage: codeness add-model [PROVIDER_INDEX] <MODEL_ID>\n",
    "\n",
    "Append MODEL_ID to the saved-model list of a configured provider\n",
    "(rust/commands.rs::provider_model_command). PROVIDER_INDEX is 1-based, a leading `#`\n",
    "is accepted, and a provider id works in the same slot; omitted, the current provider\n",
    "is used and with no current provider the first one. A multi-word MODEL_ID is joined\n",
    "with spaces. Adding a model the provider already lists succeeds without duplicating\n",
    "it, and writes the Rust config file.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `add-model`\n",
    "subcommand, only the interactive `/add-model` command\n",
    "(src/commands/add-model/index.ts).\n",
);

const REMOVE_MODEL_HELP: &str = concat!(
    "Usage: codeness remove-model [PROVIDER_INDEX] <MODEL_ID>\n",
    "\n",
    "Remove MODEL_ID from the saved-model list of a configured provider\n",
    "(rust/commands.rs::provider_model_command). PROVIDER_INDEX is 1-based, a leading `#`\n",
    "is accepted, and a provider id works in the same slot; omitted, the current provider\n",
    "is used and with no current provider the first one. A multi-word MODEL_ID is joined\n",
    "with spaces. Errors with `saved model not found: MODEL_ID` if the provider does not\n",
    "list it, and writes the Rust config file.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no\n",
    "`remove-model` subcommand, only the interactive `/remove-model` command\n",
    "(src/commands/remove-model/index.ts).\n",
);

const CONFIG_HELP: &str = concat!(
    "Usage: codeness config [show|path]\n",
    "\n",
    "`show` (the default; `details` and `--show` are accepted spellings of it) prints the\n",
    "resolved configuration directory, the config file path, whether that file exists,\n",
    "and then a fixed allowlist of scalar keys (api_format, base_url, model, max_tokens,\n",
    "current_provider_id) plus each provider's id and format\n",
    "(rust/commands.rs::config_command, print_safe_config_values). `path` prints just the\n",
    "file path. The directory honours CODENESS_CONFIG_DIR. There is no subcommand for\n",
    "writing a setting — edit the JSON, or use the interactive `/config`.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `config`\n",
    "subcommand, only the interactive `/config` command (src/commands/config/index.ts).\n",
);

const SESSION_HELP: &str = concat!(
    "Usage: codeness session [VERB ...]\n",
    "\n",
    "Inspect and edit persisted Rust-native sessions:\n",
    "  list [--dir PATH] [--limit N] [--offset N]\n",
    "  messages SESSION_ID [--limit N] [--offset N] [--include-system]\n",
    "  search QUERY\n",
    "  show SESSION_ID\n",
    "  rename SESSION_ID NAME\n",
    "  tag SESSION_ID TAG\n",
    "  rewind SESSION_ID MESSAGE_COUNT\n",
    "(rust/commands.rs::session_command). With no verb it prints that usage and exits 1.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no `session`\n",
    "subcommand, only the interactive `/session` command (src/commands/session/index.ts).\n",
);

const WORKTREE_HELP: &str = concat!(
    "Usage: codeness worktree create NAME [REPOSITORY]\n",
    "       codeness worktree remove PATH\n",
    "       codeness worktree list\n",
    "       codeness worktree status\n",
    "\n",
    "Create or remove a git worktree for use as an isolated working directory\n",
    "(rust/commands.rs::worktree_command). `create` takes the repository from\n",
    "REPOSITORY, defaulting to the current directory, and prints the resulting path, branch\n",
    "and whether it was newly created as JSON; `remove` always resolves the repository from\n",
    "the current directory. `list` prints managed worktrees (branch and path), and `status`\n",
    "prints the repository and worktree directory. Any other shape prints that usage and exits 1.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension with no legacy counterpart at all:\n",
    "legacy Claude Code has neither a `worktree` subcommand nor a `/worktree` command.\n",
);

// Mirrors of the `rust/commands.rs` PROVIDER_HELP / COMPACT_HELP blocks (r94-cli),
// in the same explicit-`\n` form as the nine above, so editing production help
// silently is impossible without changing this file deliberately.

const PROVIDER_HELP: &str = concat!(
    "Usage: codeness provider\n",
    "       codeness provider list\n",
    "       codeness provider info\n",
    "       codeness provider use <INDEX|ID>\n",
    "       codeness provider add <NAME> [FORMAT]\n",
    "       codeness provider rename <INDEX|ID> <NAME>\n",
    "       codeness provider remove <INDEX|ID>\n",
    "       codeness provider set <INDEX|ID> [--name NAME] [--format FORMAT] [--base-url URL]\n",
    "                            [--model MODEL] [--max-tokens N] [--api-key-env ENV]\n",
    "\n",
    "List, inspect and edit the configured API providers\n",
    "(rust/commands.rs::provider_command_with_options, rust/commands.rs::provider_command).\n",
    "Bare `provider` and `provider list` print the saved list, one per line as\n",
    "  #NNN NAME · FORMAT [*]  (`*` marks the current one). `info` prints the current\n",
    "provider's name, type, base URL and model. `use` selects a provider by 1-based\n",
    "index (a leading `#` is accepted) or by id. `add` creates a provider named NAME\n",
    "in FORMAT (`anthropic`, `openai` or `openai-responses`, default `anthropic`), making\n",
    "it current if none is. `rename` and `remove` take the same `<INDEX|ID>` target;\n",
    "removing the current provider promotes the first remaining one, or none. `set`\n",
    "updates non-secret fields only — a name, format, base URL, model, max tokens or\n",
    "the NAME of the environment variable holding the key (`--api-key-env`); the key\n",
    "itself is never accepted or stored. Any other shape prints the usage above and\n",
    "exits 1. The `set`/`add`/`rename`/`remove` edits require a Rust provider catalog\n",
    "and are refused (`Doge provider edits are not migrated`) against a Doge catalog.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no\n",
    "`provider` subcommand, only the interactive `/provider` command\n",
    "(src/commands/provider/index.ts).\n",
);

const COMPACT_HELP: &str = concat!(
    "Usage: codeness compact [INSTRUCTIONS]\n",
    "\n",
    "Compact the most recent Rust-native session for this working directory:\n",
    "summarize the conversation up to the current boundary with the configured\n",
    "provider and replace it with the summary (rust/main.rs::compact_command).\n",
    "INSTRUCTIONS, when given, are extra guidance for the summarization. Without a\n",
    "session it errors with `no Rust-native session found in this working\n",
    "directory`. The provider call is a real request, so a key and network path are\n",
    "needed; it prints `Compacted conversation: summarized N messages; retained M.`\n",
    "on success.\n",
    "\n",
    "Options:\n",
    "  -h, --help  Show help for this command\n",
    "\n",
    "This subcommand is a CodeNess (Rust) extension: legacy Claude Code has no\n",
    "`compact` subcommand, only the interactive `/compact` command\n",
    "(src/commands/compact/index.ts).\n",
);
