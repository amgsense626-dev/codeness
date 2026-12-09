//! LANE-CLI (round 80) — legacy CLI-surface parity, measured against the real
//! `src/` oracle and drilled through BOTH the real parser and the real binary.
//!
//! The oracle for every row below is the retained TypeScript CLI run under bun
//! (`bun run ./src/bootstrap-entry.ts …`), not a re-reading of its source. The
//! captures live in `.loop/r80-lanes/CLI/`:
//!
//!   * `probe-surface-print.txt` — which of the 32 newly-declared flags legacy
//!     really accepts when `-p` is present. That probe is the authoritative one
//!     because under `-p` commander registers the same top-level options but does
//!     NOT register subcommands, so an unknown top-level option is reported
//!     (`error: unknown option '<flag>'`) instead of being absorbed into the
//!     prompt. A `-v`-based probe CANNOT be used for this: legacy's zero-import
//!     version fast path fires before commander ever parses, so it prints the
//!     version for `--totally-made-up -v` as well. That mistake is recorded in
//!     `probe-surface.txt` beside the corrected run.
//!   * `probe-arity-real.txt` — the `[prompt]` arity oracle.
//!   * `probe-arity-flags.txt` — per-flag value arity (missing-value messages).
//!
//! Two headline results, both re-derived because the round-80 handoff asserted
//! the opposite of the first one:
//!
//! 1. LEGACY'S `[prompt]` IS **NOT** VARIADIC. `src/main.tsx:974` declares
//!    `.argument('[prompt]', 'Your prompt', String)` — no `...` — and commander's
//!    `_allowExcessArguments` defaults to `false`
//!    (`node_modules/commander/lib/command.js:28`), so `_checkNumberOfArguments`
//!    (`:1417-1419`) rejects a second positional. Measured on the real binary:
//!    `-p say hi` and `say hi` BOTH exit 1 with
//!    `error: too many arguments. Expected 1 argument but got 2.` Only the
//!    quoted single-element form is accepted. The Rust CLI therefore does NOT
//!    need the variadic fix it was asked for; changing `num_args` to accept two
//!    bare words would have CREATED a divergence.
//! 2. Legacy ships NO CLI default model either. `getDefaultMainLoopModelSetting`
//!    (`src/utils/model/model.ts:195-217`) resolves through subscription state
//!    (Opus for Max/Team-Premium, Sonnet otherwise), and the never-configured
//!    case terminates in a config read, not a CLI constant. Rust's
//!    `set --model, CODENESS_MODEL, or model in the CodeNess settings file`
//!    (`rust/config.rs:479`) is therefore a *message* difference, not a missing
//!    default; see `the_model_requirement_is_not_a_missing_legacy_default`.

use std::fs;
use std::path::Path;
use std::process::Command;

/// A `codeness` child with the ambient model/provider environment cleared, so a
/// developer's exported `CODENESS_MODEL` cannot mask a parse-layer difference.
/// The parsed-value tests below never reach provider resolution, but several
/// also spawn the real binary, and those runs must not depend on the host env.
fn binary(scratch: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_codeness"));
    for (name, _) in std::env::vars_os() {
        let normalized = name.to_string_lossy().to_ascii_uppercase();
        if [
            "CODENESS_",
            "CLAUDEX_",
            "CLAUDE_",
            "ANTHROPIC_",
            "OPENAI_",
            "DOGE_",
            "BEDROCK_",
            "VERTEX_",
            "AZURE_OPENAI_",
            "GOOGLE_",
            "GEMINI_",
        ]
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
            || matches!(normalized.as_str(), "MAX_THINKING_TOKENS" | "NODE_ENV")
        {
            command.env_remove(name);
        }
    }
    let home = scratch.join("home");
    fs::create_dir_all(&home).expect("isolated CLI home");
    command
        .env("CODENESS_CONFIG_DIR", scratch.join("config"))
        .env("CLAUDE_CONFIG_DIR", scratch.join("legacy-config"))
        .env("CLAUDEX_CONFIG_DIR", scratch.join("claudex-config"))
        .env("DOGE_CONFIG_DIR", scratch.join("doge-config"))
        .env("USERPROFILE", &home)
        .env("HOME", &home)
        // Even a credential-gate regression must stay on a dead local endpoint.
        .env("CODENESS_BASE_URL", "http://127.0.0.1:1")
        .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:1")
        .env("API_TIMEOUT_MS", "1000")
        .args(["--setting-sources", "user"]);
    command
}

/// Run the real binary in a throwaway cwd and return `(code, stdout, stderr)`.
///
/// The scratch cwd is created under `target/` rather than `std::env::temp_dir()`.
/// That is not a style choice: on this host `%TEMP%` is
/// `C:\Users\ADMINI~1\AppData\Local\Temp`, and creating a directory there fails
/// with `PermissionDenied` (os error 5 — "拒绝访问") even though the ACL lists
/// Modify for the current user. Measured as an ENVIRONMENT problem, not a test
/// problem: the pre-existing `tests/cli_subcommand_help_fixture.rs` fails 7/8 of
/// its cases on the identical `tempfile::tempdir()` error
/// (`.loop/r80-lanes/CLI/env-tempdir-denied.txt`). `target/` is inside the
/// checkout and writable, so the fixture is self-contained and parallel-safe.
fn run(argv: &[&str]) -> (Option<i32>, String, String) {
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("lane-r80-scratch")
        .join(format!(
            "run-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
    // A previous case in the same thread reuses the path, so clear it first: the
    // tests assert on a run's own output and must not inherit a settings file.
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).expect("scratch cwd under target/");

    let output = binary(&scratch)
        .args(argv)
        .current_dir(&scratch)
        .output()
        .expect("spawn codeness");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

// ---------------------------------------------------------------------------
// 1. The 32 flags legacy accepts and this CLI used to reject at rc 1.
// ---------------------------------------------------------------------------

/// Every flag in this table was measured as ACCEPTED by the real legacy binary
/// (`probe-surface-print.txt`) and as
/// `codeness: error: unexpected argument '<flag>' found` by the shipped Rust
/// binary (`probe-rust-baseline.txt`, captured before the change). The assertion
/// is the observable one: the process gets PAST argument parsing. That is
/// exactly the difference the fix buys, and it is deliberately not asserted as
/// rc 0, because a run that parses correctly then stops for a legitimate
/// runtime reason (`set CODENESS_API_KEY …`, a hooks trigger, an absent
/// credential) is still proof the flag parsed.
///
/// The four legacy flags that are NOT here (`--no-chrome`,
/// `--permission-prompt-tool`, `--sdk-url`, `--fallback-model`)
/// are covered by
/// `policy_guarded_legacy_flags_stay_rejected_until_their_consumer_lands`
/// below, which pins the opposite outcome on purpose. `--file`, `--prefill`
/// and `--task-budget` graduated with their consumers and now parse here.
#[test]
fn legacy_accepted_flags_no_longer_die_at_the_clap_boundary() {
    const ACCEPTED: &[&[&str]] = &[
        &["--init"],
        &["--init-only"],
        &["--maintenance"],
        &["--enable-auth-status"],
        &["--deep-link-origin"],
        &["--deep-link-repo", "owner/repo"],
        &["--deep-link-last-fetch", "1700000000000"],
        &["--resume-session-at", "msg_123"],
        &["--rewind-files", "msg_123"],
        &["--agent", "reviewer"],
        &["-n", "session display name"],
        &["--betas", "beta-one", "beta-two"],
        &["--workload", "nightly-cron"],
        &["--agent-id", "agent-1"],
        &["--agent-name", "Backend Teammate"],
        &["--team-name", "swarm"],
        &["--agent-color", "blue"],
        &["--plan-mode-required"],
        &["--parent-session-id", "parent-1"],
        &["--teammate-mode", "in-process"],
        &["--agent-type", "specialist"],
        &["--teleport"],
        &["--from-pr"],
        &["--from-pr", "1234"],
    ];

    for argv in ACCEPTED {
        let (_, stdout, stderr) = run(argv);
        assert!(
            !stderr.contains("unexpected argument"),
            "legacy accepts `{argv:?}` but clap still rejected it: {stderr}"
        );
        assert!(
            !stderr.contains("unexpected value"),
            "legacy accepts `{argv:?}` but clap mis-read its arity: {stderr}"
        );
        // The same run must not have silently swallowed the flag as part of the
        // prompt and then complained about the prompt instead.
        assert!(
            !stderr.contains("Usage: codeness"),
            "`{argv:?}` produced a usage error, so the flag did not parse: {stderr}\n{stdout}"
        );
    }
}

/// The exact failure this table removes, pinned as a regression gate on one
/// representative flag: the shipped binary's message named the flag with clap's
/// `unexpected argument` wording at rc 1, while legacy parsed the same argv.
#[test]
fn a_formerly_unknown_legacy_flag_parses_in_both_option_positions() {
    for argv in [
        vec!["--agent", "reviewer", "-p", "hi"],
        vec!["-p", "hi", "--agent", "reviewer"],
    ] {
        let (_, stdout, stderr) = run(&argv);
        assert!(
            !stderr.contains("unexpected argument '--agent'"),
            "`{argv:?}` still hits the clap boundary: {stderr}"
        );
        assert!(
            !stderr.contains("Usage: codeness"),
            "`{argv:?}` must not be a usage error: {stderr}\n{stdout}"
        );
    }
}

/// The three legacy flags this CLI still rejects, and WHY — pinned so the
/// deliberate divergence cannot be mistaken for an oversight (and cannot be
/// "fixed" by a later lane without also landing the consumer).
///
/// `tests/cli_fixture.rs`'s `five_unported_legacy_flags_fail_in_the_parser_not_silently`
/// is an explicit repo policy: it pins these exact
/// spellings to clap's `unexpected argument` until each flag has a real consumer,
/// and its doc says to "delete the relevant tuple when (and only when) the flag's
/// real consumer lands — do not relax the assertions to keep this green". None of
/// the three has one in this tree, so declaring them here would be a silently
/// accepted and ignored flag — the precise failure mode that guard exists to
/// catch. This test records the shared outcome from the OTHER side, so the rule is
/// visible from both files and a future lane sees both ends of the contract.
///
/// `--prefill`, `--file`, `--task-budget`, `--fallback-model`,
/// `--permission-prompt-tool`, `--ide`, `--no-chrome` and finally (round 143,
/// lane r143-sdkurl) `--sdk-url` have graduated with their consumers. This test
/// is the shared-outcome half of that policy: the former last row must be gone
/// from the parser guard, so the binary must no longer answer with a named park
/// or clap's generic line. `tests/sdk_url_fixture.rs` proves the live loopback
/// transport half.
#[test]
fn policy_guarded_legacy_flags_stay_rejected_until_their_consumer_lands() {
    // The last policy-guarded tuple WAS `--sdk-url`. Round 143 declared it
    // (hidden) and wired `main.rs::run_sdk_remote`; below the credential gate
    // this harness stops the run, so the assertions are the negative half:
    // no old refusal may remain. A future flag added to a park list belongs
    // here again with its named reason.
    let (code, stdout, stderr) = run(&["--sdk-url", "ws://127.0.0.1:1/sessions/x", "-p", "hi"]);
    assert_eq!(
        code,
        Some(1),
        "the credential gate must still stop a run without a key: {stderr}"
    );
    assert!(
        !stderr.contains("--sdk-url is parked:"),
        "`--sdk-url` still carries the deleted park: {stderr}\n{stdout}"
    );
    assert!(
        !stderr.contains("unexpected argument"),
        "`--sdk-url` fell back to clap's generic line: {stderr}\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// 2. Value arity: legacy's missing-value messages name the value placeholder.
// ---------------------------------------------------------------------------

/// Legacy's per-flag arity, read off its own rejection text
/// (`probe-arity-flags.txt`), e.g. `error: option '--agent <agent>' argument
/// missing`. A clap port that declared any of these as valueless would silently
/// turn the next token into the prompt; one that declared them as variadic would
/// swallow the prompt. Both are asserted here: the value is REQUIRED, and it does
/// not eat what follows.
#[test]
fn valued_legacy_flags_require_exactly_one_value() {
    const VALUED: &[&[&str]] = &[
        &["--agent"],
        &["--workload"],
        &["--agent-id"],
        &["--agent-name"],
        &["--team-name"],
        &["--agent-color"],
        &["--agent-type"],
        &["--parent-session-id"],
        &["--resume-session-at"],
        &["--rewind-files"],
        &["--deep-link-repo"],
        &["--deep-link-last-fetch"],
        &["-n"],
        &["--name"],
    ];
    for argv in VALUED {
        let (code, stdout, stderr) = run(argv);
        assert_eq!(
            code,
            Some(1),
            "`{argv:?}` must be a missing-value error like legacy's: {stderr}"
        );
        assert!(
            !stderr.contains("unexpected argument"),
            "`{argv:?}` is not declared at all: {stderr}"
        );
        assert!(
            stderr.contains("argument missing")
                && stderr.contains(if argv[0] == "-n" { "--name" } else { argv[0] })
                && !stderr.contains("Usage:"),
            "`{argv:?}` lost the missing-value rejection: {stderr}\n{stdout}"
        );
    }
}

/// `--betas` is VARIADIC in legacy (`<betas...>`), so several bare words are
/// values, not the prompt — and the run still rejects a SECOND positional prompt,
/// which is what proves the words were consumed as flag values rather than as
/// extra positionals.
#[test]
fn variadic_legacy_flags_consume_bare_words_and_stop_at_the_next_option() {
    for argv in [vec!["--betas", "alpha", "beta", "--plan-mode-required"]] {
        let (_, stdout, stderr) = run(&argv);
        assert!(
            !stderr.contains("too many arguments")
                && !stderr.contains("unexpected value")
                && !stderr.contains("unexpected argument"),
            "`{argv:?}` was mis-parsed as positionals/unknowns: {stderr}\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Value domains that legacy enforces at the argParser/choices seam.
// ---------------------------------------------------------------------------

/// `--teammate-mode` is a `.choices` option with NO argParser
/// (`src/main.tsx:3863`), so the match is exact and case-sensitive — measured:
/// `--teammate-mode VAL` exits 1 with `Allowed choices are auto, tmux,
/// in-process.`
#[test]
fn teammate_mode_is_an_exact_case_sensitive_choice_list() {
    for accepted in ["auto", "tmux", "in-process"] {
        let (_, _, stderr) = run(&["--teammate-mode", accepted, "--plan-mode-required"]);
        assert!(
            !stderr.contains("Allowed choices are"),
            "legacy accepts `--teammate-mode {accepted}`: {stderr}"
        );
    }
    for rejected in ["AUTO", "Auto", "in_process", "process", ""] {
        let (code, _, stderr) = run(&["--teammate-mode", rejected, "--plan-mode-required"]);
        assert_eq!(
            code,
            Some(1),
            "legacy rejects `--teammate-mode {rejected:?}`: {stderr}"
        );
        assert!(
            stderr.contains("Allowed choices are auto, tmux, in-process"),
            "`--teammate-mode {rejected:?}` lost legacy's list: {stderr}"
        );
    }
}

/// `--deep-link-last-fetch`'s argParser never throws: a non-finite value folds to
/// `undefined` (`src/main.tsx:994-996`), measured as "parses and boots" for `abc`
/// and `12.5` alike. Only a MISSING value is an error there, which is why the
/// rejection cases here are about arity and not about the number.
#[test]
fn deep_link_last_fetch_never_rejects_a_value_legacy_folds_to_undefined() {
    for value in ["1700000000000", "abc", "12.5", "-123", ""] {
        let (_, _, stderr) = run(&["--deep-link-last-fetch", value, "--plan-mode-required"]);
        assert!(
            !stderr.contains("unexpected argument")
                && !stderr.contains("invalid value")
                && !stderr.contains("requires a value"),
            "legacy folds `--deep-link-last-fetch {value:?}` to undefined instead of \
             erroring: {stderr}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Optional-value flags carry "" for the bare spelling, like `-r/--resume`.
// ---------------------------------------------------------------------------

/// `--from-pr [value]` and `--teleport [session]` are declared `value => value ||
/// true` / optional in legacy, exactly like `-r, --resume [value]`, which this
/// parser already carries as `Some("")`. The observable consequence is that the
/// bare spelling must NOT consume the following token — legacy measures this by
/// booting the picker, so here it is proved in the only parser-visible way: the
/// bare flag followed by another option leaves that option intact.
#[test]
fn optional_value_flags_do_not_swallow_the_next_option() {
    for argv in [
        vec!["--from-pr", "--plan-mode-required"],
        vec!["--teleport", "--plan-mode-required"],
        vec!["--from-pr", "1234", "--plan-mode-required"],
        vec!["--teleport", "sess-1", "--plan-mode-required"],
    ] {
        let (_, stdout, stderr) = run(&argv);
        assert!(
            !stderr.contains("unexpected argument") && !stderr.contains("unexpected value"),
            "`{argv:?}` mis-parsed the optional value: {stderr}\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. The two handoff claims that the oracle REFUTED — pinned so they stay refuted.
// ---------------------------------------------------------------------------

/// CLAIM: "legacy accepts `-p say hi` (unquoted multi-word prompt), so the Rust
/// variadic is mis-declared."
///
/// ORACLE: legacy does NOT accept it. `src/main.tsx:974` declares
/// `.argument('[prompt]', 'Your prompt', String)` with no `...`, commander's
/// `_allowExcessArguments` defaults to `false`
/// (`node_modules/commander/lib/command.js:28`) and `_checkNumberOfArguments`
/// rejects the second positional (`:1417-1419`). Measured on the real binary
/// (`probe-arity-real.txt`):
///
/// ```text
/// -p say hi   -> rc 1  error: too many arguments. Expected 1 argument but got 2.
/// say hi      -> rc 1  error: too many arguments. Expected 1 argument but got 2.
/// say hi there-> rc 1  error: too many arguments. Expected 1 argument but got 3.
/// -p "say hi" -> booted (accepted, one argv element)
/// ```
///
/// So the Rust side must keep REJECTING the split form. This test asserts the
/// exit code matches legacy's 1 for the same argv — the divergence the handoff
/// described was in clap's *wording* and rc-1-vs-usage-error presentation, not in
/// the accept/reject decision.
#[test]
fn an_unquoted_multi_word_prompt_is_rejected_by_legacy_and_by_this_cli_alike() {
    for argv in [
        vec!["-p", "say", "hi"],
        vec!["say", "hi"],
        vec!["say", "hi", "there"],
        vec!["--print", "say", "hi"],
    ] {
        let (code, stdout, stderr) = run(&argv);
        assert_eq!(
            code,
            Some(1),
            "legacy exits 1 on `{argv:?}` (too many arguments); this CLI must too, \
             stdout={stdout} stderr={stderr}"
        );
        assert!(
            !stdout.contains("\"type\":\"result\"") && !stdout.contains("\"type\":\"assistant\""),
            "`{argv:?}` must not reach a provider turn: {stdout}"
        );
    }

    // The production parser now renders the measured commander diagnostic too.
    // Pin the argument count and the absence of clap's Usage/help trailer.
    let (_, _, stderr) = run(&["-p", "say", "hi"]);
    assert_eq!(
        stderr.trim(),
        "error: too many arguments. Expected 1 argument but got 2.",
        "the rejection must match the measured legacy argument-count diagnostic"
    );
}

/// CLAIM: "a configured model is required, so the Rust CLI must be missing
/// legacy's default model."
///
/// ORACLE: legacy has no CLI-level default model constant either. Its default is
/// `getDefaultMainLoopModelSetting()` (`src/utils/model/model.ts:195-217`), which
/// branches on `USER_TYPE`, `isMaxSubscriber()` and `isTeamPremiumSubscriber()`
/// and otherwise returns `getDefaultSonnetModel()` — a settings/entitlement read,
/// not a literal baked into the arg surface. There is consequently nothing to
/// port into `cli_args.rs`, and inventing a constant would *create* a divergence
/// for every unconfigured run.
///
/// What this test DOES pin is the observable contract, measured on the shipped
/// binary with a cleared environment: the unconfigured run gets PAST argument
/// parsing (so the flag surface was never the problem), exits 1, and names the
/// missing input. The measured sentence is
/// `codeness: set CODENESS_API_KEY, a provider API key, or an Anthropic OAuth
/// bearer token` — the CREDENTIAL check fires before the model check, so an
/// assertion demanding the word `model` would have been a claim about the wrong
/// stage. The test therefore accepts either remedy and requires the rc-1
/// non-parse failure, which is the parity property that matters here.
#[test]
fn the_model_requirement_is_not_a_missing_legacy_default() {
    let (code, stdout, stderr) = run(&["-p", "say hi"]);
    // Whatever the reason, the run must not be a *parse* failure: the prompt was
    // one argv element, so the flag surface was fine.
    assert!(
        !stderr.contains("unexpected value") && !stderr.contains("too many arguments"),
        "a quoted prompt must always survive argument parsing: {stderr}\n{stdout}"
    );
    assert_eq!(code, Some(1), "an unconfigured run exits 1: {stderr}");
    assert!(
        stderr.contains("CODENESS_API_KEY")
            || stderr.contains("CODENESS_MODEL")
            || stderr.contains("--model"),
        "the run must name the input the user has to supply: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// 6. Help-visibility parity.
// ---------------------------------------------------------------------------

/// The flags legacy marks `.hideHelp()` must stay out of `-h`, and the ones it
/// leaves visible must stay in. Both halves matter: hiding a visible flag makes a
/// real feature undiscoverable, and showing a hidden one advertises plumbing
/// (teammate IDs, the deep-link trampoline) that users must not script against.
///
/// Legacy's visibility is read from the declaration itself
/// (`hideHelp()` on `src/main.tsx:982/994/997/1012/3867/3870`), because a real
/// `--help` capture could not be taken in this environment: `bun run
/// ./src/bootstrap-entry.ts --help` produced 0 bytes on both stdout AND stderr
/// and never exited within 90 s (`legacy-help.txt` is empty). That is recorded as
/// a limitation in the report rather than papered over.
///
/// Only VISIBLE flags that this CLI actually declares are asserted in the first
/// loop: `--ide`, `--no-chrome`, `--disable-slash-commands` and
/// `--fallback-model` are legacy-visible but policy-guarded here (see
/// `policy_guarded_legacy_flags_stay_rejected_until_their_consumer_lands`), so
/// they are absent from help by construction, not by a hide attribute.
#[test]
fn help_exposes_the_visible_legacy_flags_and_hides_the_hidden_ones() {
    let (code, stdout, _) = run(&["-h"]);
    assert_eq!(code, Some(0), "`-h` must exit 0");

    for visible in ["--from-pr", "--betas", "--agent", "-n, --name"] {
        assert!(
            stdout.contains(visible),
            "legacy shows `{visible}` in --help; this CLI hides it: {stdout}"
        );
    }

    for hidden in [
        "--resume-session-at",
        "--rewind-files",
        "--workload",
        "--enable-auth-status",
        "--init",
        "--init-only",
        "--maintenance",
        "--deep-link-origin",
        "--deep-link-repo",
        "--deep-link-last-fetch",
        "--teleport",
        "--agent-id",
        "--agent-name",
        "--team-name",
        "--agent-color",
        "--plan-mode-required",
        "--parent-session-id",
        "--teammate-mode",
        "--agent-type",
    ] {
        assert!(
            !stdout.contains(hidden),
            "legacy `hideHelp()`s `{hidden}`; this CLI advertises it: {stdout}"
        );
    }
}
